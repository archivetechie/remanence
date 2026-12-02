//! `rem put` — archive local files onto tape through the daemon write path.
//!
//! This is the operator-facing counterpart of the orchestrator write path. It
//! drives exactly the same Layer 5 session RPCs (`OpenWriteSession` →
//! `AppendObject` → `CheckpointSession` → `CloseWriteSession`) over the local
//! socket, so pool policy, capacity reserve, media-readiness fences, and
//! checkpoint durability all apply unchanged. There is deliberately no second,
//! daemon-less write path: a put that bypassed the daemon would also bypass
//! every safety the daemon exists to enforce.
//!
//! Granularity follows the wired API slice: one input file becomes one object
//! whose single member carries the file's archive path (the same mapping the
//! orchestrator uses). Directories are walked like `tar`: `rem put photos/`
//! archives `photos/<...>` members, one object each.
//!
//! With `--stored-object --in-place`, one finished object on the daemon's
//! host is hashed once and named in a local start, followed only by Finish.
//! The daemon links it into its spool and applies canonical admission.
//!
//! The receipt printed at the end comes from the daemon's checkpoint response
//! (with a catalog lookup as fallback), never from the append acknowledgement
//! alone: an object is only reported with a tape position once the daemon has
//! committed it.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::Args;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use uuid::Uuid;

use remanence_api::pb;

use crate::media_readiness::wait_before_open_retry;

use crate::{
    connect_daemon, daemon_runtime, finish_daemon_client_result, parse_element_addr, status_error,
    DaemonClientError, DEFAULT_DAEMON_ENDPOINT,
};

const DEFAULT_PUT_CHUNK_BYTES: usize = 1_048_576;
const MAX_PUT_CHUNK_BYTES: usize = 64 * 1024 * 1024;

/// Arguments for `rem put`.
#[derive(Args, Debug)]
pub(crate) struct PutArgs {
    /// Files or directories to archive. Directories are walked recursively;
    /// each regular file becomes one object.
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Target tape pool id. When omitted and exactly one pool is configured,
    /// that pool is used. With --tape it is the mandatory pool guard: the
    /// pool you believe that tape belongs to.
    #[arg(long, value_name = "POOL_ID", conflicts_with = "drive")]
    pool: Option<String>,

    /// Pin a specific tape by UUID; the daemon mounts it into a free drive
    /// if needed. Requires --pool naming the tape's pool — pinning replaces
    /// pool selection, never admission, and a pool mismatch is a refusal.
    #[arg(
        long,
        alias = "tape-uuid",
        value_name = "UUID",
        conflicts_with = "drive",
        requires = "pool"
    )]
    tape: Option<String>,

    /// Target drive element address (accepts `0x0100` or decimal). Writes to
    /// whatever tape that drive currently holds. (The daemon currently wires
    /// pool targets only and rejects this at open; the flag is ahead of that
    /// slice.)
    #[arg(long, value_name = "ELEMENT", value_parser = parse_element_addr)]
    drive: Option<u16>,

    /// Library serial. Optional constraint with --pool; required with --drive
    /// when more than one library is attached.
    #[arg(long, value_name = "SERIAL", conflicts_with = "tape")]
    library: Option<String>,

    /// Caller object id recorded in the catalog. Only valid with a single
    /// input file; the default is the file's archive path.
    #[arg(long, value_name = "ID")]
    id: Option<String>,

    /// Treat the single input as an already-built plaintext REM-OBJECT and
    /// write its validated bytes verbatim instead of wrapping it again.
    #[arg(long, requires_all = ["id", "stored_object_id"])]
    stored_object: bool,

    /// Name the finished file on the daemon's host instead of transferring it.
    /// Requires a configured local source root on the spool's filesystem.
    #[arg(long, requires = "stored_object")]
    in_place: bool,

    /// Embedded REM-OBJECT UUID guard for --stored-object.
    #[arg(long, value_name = "UUID", requires = "stored_object")]
    stored_object_id: Option<String>,

    /// Extra caller metadata as key=value. Repeatable. The `path` key is
    /// reserved (it carries the member's archive path).
    #[arg(long, value_name = "KEY=VALUE")]
    meta: Vec<String>,

    /// Append chunk size in bytes.
    #[arg(long, default_value_t = DEFAULT_PUT_CHUNK_BYTES, value_name = "BYTES")]
    chunk_bytes: usize,

    /// Fail immediately instead of waiting for media readiness (tape loads).
    #[arg(long)]
    no_wait: bool,

    /// Daemon gRPC endpoint URI.
    #[arg(long, value_name = "URI", default_value = DEFAULT_DAEMON_ENDPOINT)]
    endpoint: String,

    /// Emit stable CLI-shaped JSON.
    #[arg(long)]
    json: bool,
}

pub(crate) fn run_put_command(
    args: &PutArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let result =
        daemon_runtime().and_then(|runtime| runtime.block_on(async { put(args, out, err).await }));
    finish_daemon_client_result(result, args.json, err)
}

/// One file scheduled for archiving.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PutInput {
    fs_path: PathBuf,
    archive_path: String,
    size_bytes: u64,
}

/// The resolved write target, one-to-one with the proto `oneof`.
enum PutTarget {
    Pool {
        pool_id: String,
        library_uuid: Vec<u8>,
    },
    Tape {
        tape_uuid: Vec<u8>,
        required_pool_id: String,
    },
    Drive {
        library_uuid: Vec<u8>,
        element: u16,
    },
}

impl PutTarget {
    fn to_proto(&self) -> pb::open_write_session_request::Target {
        match self {
            Self::Pool {
                pool_id,
                library_uuid,
            } => pb::open_write_session_request::Target::PoolTarget(pb::TapePoolTarget {
                pool_id: pool_id.clone(),
                library_uuid: library_uuid.clone(),
                mount_if_needed: true,
            }),
            Self::Tape {
                tape_uuid,
                required_pool_id,
            } => pb::open_write_session_request::Target::TapeTarget(pb::TapeTarget {
                tape_uuid: tape_uuid.clone(),
                mount_if_needed: true,
                required_pool_id: required_pool_id.clone(),
                allow_unpooled: false,
            }),
            Self::Drive {
                library_uuid,
                element,
            } => pb::open_write_session_request::Target::DriveTarget(pb::DriveTarget {
                library_uuid: library_uuid.clone(),
                drive_element_address: u32::from(*element),
                required_pool_id: String::new(),
            }),
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Pool { pool_id, .. } => format!("pool {pool_id}"),
            Self::Tape {
                tape_uuid,
                required_pool_id,
            } => format!("tape {} (pool {required_pool_id})", format_uuid(tape_uuid)),
            Self::Drive { element, .. } => format!("drive 0x{element:04x}"),
        }
    }
}

async fn put(
    args: &PutArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), DaemonClientError> {
    if args.chunk_bytes == 0 || args.chunk_bytes > MAX_PUT_CHUNK_BYTES {
        return Err(DaemonClientError::client(format!(
            "--chunk-bytes must be between 1 and {MAX_PUT_CHUNK_BYTES}"
        )));
    }

    if args.in_place && !args.stored_object {
        return Err(DaemonClientError::client(
            "--in-place requires --stored-object",
        ));
    }
    let mut warnings = Vec::new();
    let inputs = if args.in_place {
        vec![in_place_input(&args.paths).map_err(DaemonClientError::client)?]
    } else {
        collect_inputs(&args.paths, &mut warnings).map_err(DaemonClientError::client)?
    };
    for warning in &warnings {
        let _ = writeln!(err, "warning: {warning}");
    }
    if let Some(id) = &args.id {
        if inputs.len() != 1 {
            return Err(DaemonClientError::client(format!(
                "--id {id:?} needs exactly one input file; got {}",
                inputs.len()
            )));
        }
    }
    if args.stored_object && inputs.len() != 1 {
        return Err(DaemonClientError::client(format!(
            "--stored-object needs exactly one regular input file; got {}",
            inputs.len()
        )));
    }
    if args.stored_object && args.id.is_none() {
        return Err(DaemonClientError::client(
            "--stored-object requires an explicit --id matching the embedded caller id",
        ));
    }
    if args.stored_object && !args.meta.is_empty() {
        return Err(DaemonClientError::client(
            "--meta cannot alter an already-built --stored-object",
        ));
    }
    let stored_object_id = args
        .stored_object_id
        .as_deref()
        .map(|value| {
            let uuid = Uuid::parse_str(value).map_err(|_| {
                DaemonClientError::client(
                    "--stored-object-id must be a non-nil canonical lowercase UUID",
                )
            })?;
            if uuid.is_nil() || uuid.to_string() != value {
                return Err(DaemonClientError::client(
                    "--stored-object-id must be a non-nil canonical lowercase UUID",
                ));
            }
            Ok(*uuid.as_bytes())
        })
        .transpose()?;
    if args.stored_object && stored_object_id.is_none() {
        return Err(DaemonClientError::client(
            "--stored-object requires --stored-object-id",
        ));
    }
    if !args.stored_object && stored_object_id.is_some() {
        return Err(DaemonClientError::client(
            "--stored-object-id is valid only with --stored-object",
        ));
    }
    let extra_meta = parse_meta(&args.meta).map_err(DaemonClientError::client)?;

    let channel = connect_daemon(&args.endpoint)
        .await
        .map_err(DaemonClientError::from)?;
    crate::observe_daemon(&channel, args.json).await?;
    let target = resolve_target(args, channel.clone()).await?;

    let total_bytes: u64 = inputs.iter().map(|input| input.size_bytes).sum();
    let _ = writeln!(
        err,
        "writing {} file{} ({}) to {}",
        inputs.len(),
        if inputs.len() == 1 { "" } else { "s" },
        format_bytes(total_bytes),
        target.describe(),
    );

    let mut client =
        pb::write_session_service_client::WriteSessionServiceClient::new(channel.clone());
    let session_id =
        open_write_session(channel.clone(), &mut client, &target, args.no_wait, err).await?;

    // Append every file; abort the whole session on the first failure rather
    // than leaving it open for the daemon to declare orphaned later.
    let mut appended: Vec<(PutInput, pb::ObjectRecord)> = Vec::with_capacity(inputs.len());
    for input in inputs {
        let caller_object_id = args
            .id
            .clone()
            .unwrap_or_else(|| input.archive_path.clone());
        let started = Instant::now();
        let record = match append_one(
            &mut client,
            &session_id,
            &input,
            &caller_object_id,
            &extra_meta,
            args,
            stored_object_id,
        )
        .await
        {
            Ok(record) => record,
            Err(error) => {
                // Precision matters in both directions here: a successful
                // abort discards appends the daemon has not checkpointed
                // (though an automatic checkpoint may already have committed
                // earlier objects), while a FAILED abort leaves the session
                // open with its appends recoverable. Claiming "discarded"
                // after a failed abort would invite destructive recovery.
                let disposition = if abort_write_session(&mut client, &session_id, err).await {
                    "session aborted — objects not yet checkpointed by the \
                     daemon were discarded (check `rem archive list` for any \
                     that were)"
                } else {
                    "the abort also failed, so the session was left open; the \
                     daemon will declare it orphaned and its appends remain \
                     recoverable"
                };
                return Err(DaemonClientError::client(format!(
                    "append {} failed: {}; {disposition}",
                    input.archive_path, error.message
                )));
            }
        };
        let elapsed = started.elapsed().as_secs_f64();
        let rate = if elapsed > 0.0 {
            input.size_bytes as f64 / elapsed / (1024.0 * 1024.0)
        } else {
            0.0
        };
        let _ = writeln!(
            err,
            "  {} ({}) spooled at {:.0} MiB/s, pending checkpoint",
            input.archive_path,
            format_bytes(input.size_bytes),
            rate,
        );
        appended.push((input, record));
    }

    // Durability barrier: the checkpoint response is the daemon's statement of
    // what is actually committed on tape.
    // A failure past this point leaves the session open rather than aborting
    // it: the appended data is spooled or partially committed, and abort
    // would discard it. The daemon will declare the session orphaned, and
    // orphaned sessions are recoverable.
    let session_context = |stage: &str, error: DaemonClientError| {
        DaemonClientError::client(format!(
            "{stage} failed for session {}: {}; the session was left open and \
             the daemon will declare it orphaned (recoverable)",
            format_uuid(&session_id),
            error.message,
        ))
    };
    let checkpoint = client
        .checkpoint_session(pb::CheckpointSessionRequest {
            session_id: session_id.clone(),
            idempotency_key: None,
        })
        .await
        .map_err(|status| session_context("checkpoint", status_error(status)))?
        .into_inner();
    let session = client
        .close_write_session(pb::CloseWriteSessionRequest {
            session_id: session_id.clone(),
            idempotency_key: None,
        })
        .await
        .map_err(|status| session_context("close", status_error(status)))?
        .into_inner();

    let mut committed: HashMap<Vec<u8>, pb::ObjectRecord> = checkpoint
        .committed_objects
        .into_iter()
        .map(|object| (object.object_id.clone(), object))
        .collect();

    // An auto-checkpoint may have committed early objects before our explicit
    // barrier; those are absent from the barrier's response, so fall back to
    // the catalog rather than reporting them uncommitted. Verification
    // failures accumulate instead of aborting the loop: one failed lookup
    // must not discard the receipts of every object that IS confirmed. The
    // two failure kinds stay distinct — "the catalog call failed" leaves the
    // object's fate unknown, "no committed copy" is the daemon saying it is
    // not on tape.
    let total_appended = appended.len();
    let mut catalog = pb::catalog_client::CatalogClient::new(channel.clone());
    let mut receipts = Vec::with_capacity(appended.len());
    let mut unverified = Vec::new();
    for (input, record) in appended {
        let object = match committed.remove(&record.object_id) {
            Some(object) => object,
            None => match catalog
                .get_object(pb::GetObjectRequest {
                    pool_id: String::new(),
                    key: Some(pb::get_object_request::Key::ObjectId(
                        record.object_id.clone(),
                    )),
                })
                .await
            {
                Ok(response) => response.into_inner(),
                Err(status) => {
                    unverified.push(format!(
                        "{} (object {}): commit state unknown — catalog \
                         lookup failed: {}",
                        input.archive_path,
                        format_uuid(&record.object_id),
                        status.message(),
                    ));
                    continue;
                }
            },
        };
        if object.copies.is_empty() {
            unverified.push(format!(
                "{} (object {}): daemon reports no committed copy",
                input.archive_path,
                format_uuid(&record.object_id),
            ));
            continue;
        }
        receipts.push((input, object));
    }

    let voltags = resolve_voltags(&mut catalog, &receipts).await;
    print_receipt(args, &target, &session, &receipts, &voltags, out)
        .map_err(DaemonClientError::from)?;
    if !unverified.is_empty() {
        return Err(DaemonClientError::client(format!(
            "{} of {} objects confirmed committed (receipts above); {} not \
             confirmed: {}",
            receipts.len(),
            total_appended,
            unverified.len(),
            unverified.join("; "),
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Input collection

/// Select one regular local source before directory walking or archive-path
/// normalization. Keep links and parent components in the absolute wire spelling;
/// the daemon, in its own mount namespace, enforces the local-source boundary.
fn in_place_input(paths: &[PathBuf]) -> Result<PutInput, String> {
    if paths.len() != 1 {
        return Err(format!(
            "--stored-object needs exactly one regular input file; got {}",
            paths.len()
        ));
    }
    let path = &paths[0];
    let refuse = || {
        format!(
            "--in-place takes exactly one regular file: {}",
            path.display()
        )
    };
    let metadata =
        std::fs::metadata(path).map_err(|error| format!("stat {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(refuse());
    }
    let absolute = if path.is_absolute() {
        path.clone()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("current directory: {error}"))?
            .join(path)
    };
    let spelling = absolute.to_str().ok_or_else(refuse)?.to_owned();
    Ok(PutInput {
        fs_path: absolute,
        archive_path: spelling,
        size_bytes: metadata.len(),
    })
}

/// Walk the CLI paths into a deterministic, collision-checked input list.
/// Directories are walked recursively in sorted order; non-regular directory
/// entries are skipped with a warning. Archive-path collisions are an error:
/// two members with one name would silently shadow each other at restore.
fn collect_inputs(paths: &[PathBuf], warnings: &mut Vec<String>) -> Result<Vec<PutInput>, String> {
    let mut inputs = Vec::new();
    let mut stripped_absolute = false;
    for path in paths {
        let metadata =
            std::fs::metadata(path).map_err(|error| format!("stat {}: {error}", path.display()))?;
        if metadata.is_file() {
            inputs.push(PutInput {
                fs_path: path.clone(),
                archive_path: archive_path_for(path, &mut stripped_absolute)?,
                size_bytes: metadata.len(),
            });
        } else if metadata.is_dir() {
            walk_dir(path, &mut inputs, warnings, &mut stripped_absolute)?;
        } else {
            warnings.push(format!("skipping {}: not a regular file", path.display()));
        }
    }
    if stripped_absolute {
        warnings.push("removing leading '/' from archive member paths".to_string());
    }
    if inputs.is_empty() {
        return Err("no regular files to archive".to_string());
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut collisions: Vec<&str> = Vec::new();
    for input in &inputs {
        if !seen.insert(&input.archive_path) {
            collisions.push(&input.archive_path);
        }
    }
    if !collisions.is_empty() {
        return Err(format!(
            "archive path collision{}: {} — members would shadow each other; \
             archive the colliding inputs in separate invocations",
            if collisions.len() == 1 { "" } else { "s" },
            collisions.join(", "),
        ));
    }
    Ok(inputs)
}

fn walk_dir(
    dir: &Path,
    inputs: &mut Vec<PutInput>,
    warnings: &mut Vec<String>,
    stripped_absolute: &mut bool,
) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|error| format!("read directory {}: {error}", dir.display()))?
        .collect::<Result<_, _>>()
        .map_err(|error| format!("read directory {}: {error}", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        // symlink_metadata inside the walk: following links out of the tree
        // would silently archive content the operator did not name.
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("stat {}: {error}", path.display()))?;
        if metadata.is_dir() {
            walk_dir(&path, inputs, warnings, stripped_absolute)?;
        } else if metadata.is_file() {
            inputs.push(PutInput {
                archive_path: archive_path_for(&path, stripped_absolute)?,
                fs_path: path,
                size_bytes: metadata.len(),
            });
        } else {
            warnings.push(format!("skipping {}: not a regular file", path.display()));
        }
    }
    Ok(())
}

/// Map a filesystem path to its archive member path, tar-style: leading `/`
/// and `.` components drop, `..` is refused outright — a member path that
/// escapes its root is exactly the restore-time surprise this tool exists to
/// prevent.
pub(crate) fn archive_path_for(
    path: &Path,
    stripped_absolute: &mut bool,
) -> Result<String, String> {
    use std::path::Component;
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => match part.to_str() {
                Some(part) => parts.push(part),
                None => {
                    return Err(format!(
                        "{}: non-UTF-8 path components are not supported",
                        path.display()
                    ));
                }
            },
            Component::RootDir | Component::Prefix(_) => *stripped_absolute = true,
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "{}: '..' components are not allowed in archive paths; \
                     resolve the path first",
                    path.display()
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("{}: empty archive path", path.display()));
    }
    Ok(parts.join("/"))
}

/// Parse repeated `--meta key=value` pairs. `path` is reserved: the daemon
/// reads it as the member's archive path, which put owns.
fn parse_meta(specs: &[String]) -> Result<HashMap<String, String>, String> {
    let mut meta = HashMap::new();
    for spec in specs {
        let (key, value) = spec
            .split_once('=')
            .ok_or_else(|| format!("--meta {spec:?} is not key=value"))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("--meta {spec:?} has an empty key"));
        }
        if key == "path" {
            return Err("--meta key \"path\" is reserved for the archive member path".to_string());
        }
        if meta.insert(key.to_string(), value.to_string()).is_some() {
            return Err(format!("--meta key {key:?} given twice"));
        }
    }
    Ok(meta)
}

// ---------------------------------------------------------------------------
// Target resolution

async fn resolve_target(args: &PutArgs, channel: Channel) -> Result<PutTarget, DaemonClientError> {
    if let Some(tape) = &args.tape {
        let tape_uuid = Uuid::parse_str(tape.trim())
            .map_err(|error| DaemonClientError::client(format!("--tape {tape:?}: {error}")))?;
        // clap enforces `requires = "pool"`; the expect documents the invariant.
        let required_pool_id = args
            .pool
            .as_deref()
            .expect("clap requires --pool with --tape")
            .trim()
            .to_string();
        return Ok(PutTarget::Tape {
            tape_uuid: tape_uuid.as_bytes().to_vec(),
            required_pool_id,
        });
    }
    if let Some(element) = args.drive {
        let library_uuid = resolve_library_uuid(channel, args.library.as_deref(), true).await?;
        return Ok(PutTarget::Drive {
            library_uuid,
            element,
        });
    }
    let library_uuid =
        resolve_library_uuid(channel.clone(), args.library.as_deref(), false).await?;
    let pool_id = match &args.pool {
        Some(pool) => pool.trim().to_string(),
        None => {
            let pools = pb::catalog_client::CatalogClient::new(channel)
                .list_tape_pools(pb::ListTapePoolsRequest {
                    page_token: None,
                    page_size: 0,
                })
                .await
                .map_err(status_error)?
                .into_inner()
                .pools;
            choose_default_pool(&pools).map_err(DaemonClientError::client)?
        }
    };
    Ok(PutTarget::Pool {
        pool_id,
        library_uuid,
    })
}

/// The zero-config case: one configured pool needs no `--pool`. More than one
/// means the choice is real policy, so it must be explicit.
fn choose_default_pool(pools: &[pb::TapePool]) -> Result<String, String> {
    match pools {
        [] => Err(
            "no tape pools are configured; declare one in the daemon config \
             or pass --tape/--drive"
                .to_string(),
        ),
        [only] => Ok(only.pool_id.clone()),
        many => Err(format!(
            "{} pools are configured ({}); pass --pool to choose one",
            many.len(),
            many.iter()
                .map(|pool| pool.pool_id.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

async fn resolve_library_uuid(
    channel: Channel,
    serial: Option<&str>,
    required: bool,
) -> Result<Vec<u8>, DaemonClientError> {
    let serial = serial.map(str::trim).filter(|serial| !serial.is_empty());
    if serial.is_none() && !required {
        return Ok(Vec::new());
    }
    let libraries = pb::library_service_client::LibraryServiceClient::new(channel)
        .list_libraries(())
        .await
        .map_err(status_error)?
        .into_inner()
        .libraries;
    match serial {
        Some(serial) => libraries
            .into_iter()
            .find(|library| library.library_serial == serial)
            .map(|library| library.library_uuid)
            .ok_or_else(|| {
                DaemonClientError::client(format!("library serial {serial:?} not found by daemon"))
            }),
        None => match libraries.as_slice() {
            [only] => Ok(only.library_uuid.clone()),
            _ => Err(DaemonClientError::client(format!(
                "--drive needs --library when {} libraries are attached",
                libraries.len()
            ))),
        },
    }
}

// ---------------------------------------------------------------------------
// Session lifecycle

async fn open_write_session(
    channel: Channel,
    client: &mut pb::write_session_service_client::WriteSessionServiceClient<Channel>,
    target: &PutTarget,
    no_wait: bool,
    err: &mut dyn Write,
) -> Result<Vec<u8>, DaemonClientError> {
    let request = || pb::OpenWriteSessionRequest {
        target: Some(target.to_proto()),
        body_format: Some("rem-object-v1".to_string()),
        idempotency_key: None,
        recover_session_id: None,
    };
    match client.open_write_session(request()).await {
        Ok(response) => Ok(response.into_inner().session_id),
        // The daemon marks only UNAVAILABLE; wait_before_open_retry waits or retries
        // only qualifying FAILED_PRECONDITION statuses. If the producer ever marks
        // a retryable FAILED_PRECONDITION, restore the wait for that status.
        Err(status) if !no_wait && remanence_api::status_marks_torn_tail(&status) => {
            Err(crate::torn_tail_inspection::daemon_put_error(status))
        }
        Err(status) if !no_wait => {
            wait_before_open_retry(channel, &status, err).await?;
            Ok(client
                .open_write_session(request())
                .await
                .map_err(crate::torn_tail_inspection::daemon_put_error)?
                .into_inner()
                .session_id)
        }
        Err(status) => Err(crate::torn_tail_inspection::daemon_put_error(status)),
    }
}

/// Best-effort abort. Returns whether the daemon acknowledged it, so the
/// caller's error message can state the true session disposition.
async fn abort_write_session(
    client: &mut pb::write_session_service_client::WriteSessionServiceClient<Channel>,
    session_id: &[u8],
    err: &mut dyn Write,
) -> bool {
    match client
        .abort_write_session(pb::AbortWriteSessionRequest {
            session_id: session_id.to_vec(),
            idempotency_key: None,
            reason: Some("rem put: append failed, aborting the batch".to_string()),
        })
        .await
    {
        Ok(_) => true,
        Err(status) => {
            let _ = writeln!(
                err,
                "warning: abort of session {} failed ({})",
                format_uuid(session_id),
                status.message(),
            );
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Append

async fn append_one(
    client: &mut pb::write_session_service_client::WriteSessionServiceClient<Channel>,
    session_id: &[u8],
    input: &PutInput,
    caller_object_id: &str,
    extra_meta: &HashMap<String, String>,
    args: &PutArgs,
    stored_object_id: Option<[u8; 16]>,
) -> Result<pb::ObjectRecord, DaemonClientError> {
    // Pre-hash so the daemon can admit the append in overlap mode and verify
    // the spooled bytes against a digest it received before the first chunk.
    // Streamed inputs need another read for chunks; a local start sends only
    // the already-validated absolute spelling after this one hashing read.
    let content_sha256 = hash_file(&input.fs_path).await?;
    let mtime = remanence_stream::metadata_mtime(
        &std::fs::metadata(&input.fs_path).map_err(|e| DaemonClientError::client(e.to_string()))?,
    );

    let in_place = args.in_place;
    let chunk_bytes = args.chunk_bytes;
    let (tx, rx) = tokio::sync::mpsc::channel::<pb::AppendObjectMessage>(8);
    let session_id_owned = session_id.to_vec();
    let fs_path = input.fs_path.clone();
    let archive_path = input.archive_path.clone();
    let caller_object_id = caller_object_id.to_string();
    let declared_size_bytes = input.size_bytes;
    let mut caller_metadata = extra_meta.clone();
    caller_metadata.insert("path".to_string(), archive_path.clone());

    let sender = tokio::spawn(async move {
        let digest = pb::Digest {
            algorithm: "sha256".to_string(),
            value: content_sha256.to_vec(),
        };
        let start_payload = match stored_object_id {
            Some(object_id) if in_place => pb::append_object_message::Payload::CanonicalLocalStart(
                pb::AppendCanonicalLocalObjectStart {
                    session_id: session_id_owned.clone(),
                    declared_size_bytes,
                    expected_plaintext_digest: Some(digest.clone()),
                    expected_object_id: object_id.to_vec(),
                    expected_caller_object_id: caller_object_id,
                    local_source_path: fs_path
                        .to_str()
                        .expect("in-place input was checked as absolute UTF-8 before connecting")
                        .to_owned(),
                },
            ),
            Some(object_id) => pb::append_object_message::Payload::CanonicalStart(
                pb::AppendCanonicalPlaintextObjectStart {
                    session_id: session_id_owned.clone(),
                    declared_size_bytes,
                    expected_plaintext_digest: Some(digest.clone()),
                    source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
                    expected_object_id: object_id.to_vec(),
                    expected_caller_object_id: caller_object_id,
                },
            ),
            None => pb::append_object_message::Payload::Start(pb::AppendObjectStart {
                session_id: session_id_owned.clone(),
                // `rem put` names the object (the archive path when the
                // operator gave no --id), knows the size it stat'ed,
                // hashes, and supplies no manifest.
                caller_object_id,
                caller_metadata,
                declared_size_bytes: Some(declared_size_bytes),
                body_format_manifest: None,
                mtime,
                expected_content_sha256: Some(content_sha256.to_vec()),
                expected_content_digest: Some(digest.clone()),
                source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
            }),
        };
        tx.send(pb::AppendObjectMessage {
            payload: Some(start_payload),
        })
        .await
        .map_err(|_| "append stream closed before Start".to_string())?;

        if !in_place {
            let mut file = tokio::fs::File::open(&fs_path)
                .await
                .map_err(|error| format!("open {}: {error}", fs_path.display()))?;
            let mut buffer = vec![0_u8; chunk_bytes];
            loop {
                let read = file
                    .read(&mut buffer)
                    .await
                    .map_err(|error| format!("read {}: {error}", fs_path.display()))?;
                if read == 0 {
                    break;
                }
                tx.send(pb::AppendObjectMessage {
                    payload: Some(pb::append_object_message::Payload::Chunk(
                        pb::AppendObjectChunk {
                            session_id: session_id_owned.clone(),
                            data: buffer[..read].to_vec(),
                        },
                    )),
                })
                .await
                .map_err(|_| "append stream closed mid-transfer".to_string())?;
            }
        }

        tx.send(pb::AppendObjectMessage {
            payload: Some(pb::append_object_message::Payload::Finish(
                pb::AppendObjectFinish {
                    session_id: session_id_owned,
                    expected_content_sha256: Some(content_sha256.to_vec()),
                    expected_content_digest: Some(digest),
                },
            )),
        })
        .await
        .map_err(|_| "append stream closed before Finish".to_string())?;
        Ok::<(), String>(())
    });

    let append = client.append_object(ReceiverStream::new(rx)).await;
    let sender_result = sender.await.map_err(|error| {
        DaemonClientError::client(format!("append sender task failed: {error}"))
    })?;
    // When the server rejects the stream early, the sender sees a closed
    // channel; the server's status is the real error, so prefer it.
    match (append, sender_result) {
        (Ok(response), _) => Ok(response.into_inner()),
        (Err(status), Ok(())) => Err(status_error(status)),
        (Err(status), Err(sender_error)) if sender_error.contains("closed") => {
            Err(status_error(status))
        }
        (Err(_), Err(sender_error)) => Err(DaemonClientError::client(sender_error)),
    }
}

async fn hash_file(path: &Path) -> Result<[u8; 32], DaemonClientError> {
    let mut file = tokio::fs::File::open(path).await.map_err(|error| {
        DaemonClientError::client(format!("open {} for hashing: {error}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; DEFAULT_PUT_CHUNK_BYTES];
    loop {
        let read = file.read(&mut buffer).await.map_err(|error| {
            DaemonClientError::client(format!("hash {}: {error}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

// ---------------------------------------------------------------------------
// Receipt

/// Best-effort voltag lookup for the receipt. A failure here never fails the
/// put: the write is already committed, and the UUID still identifies the
/// tape.
async fn resolve_voltags(
    catalog: &mut pb::catalog_client::CatalogClient<Channel>,
    receipts: &[(PutInput, pb::ObjectRecord)],
) -> HashMap<Vec<u8>, String> {
    let mut voltags = HashMap::new();
    for (_, object) in receipts {
        for copy in &object.copies {
            if voltags.contains_key(&copy.tape_uuid) {
                continue;
            }
            if let Ok(response) = catalog
                .get_tape(pb::GetTapeRequest {
                    tape_uuid: copy.tape_uuid.clone(),
                })
                .await
            {
                let tape = response.into_inner();
                if let Some(voltag) = tape.voltag {
                    voltags.insert(copy.tape_uuid.clone(), voltag);
                }
            }
        }
    }
    voltags
}

fn print_receipt(
    args: &PutArgs,
    target: &PutTarget,
    session: &pb::WriteSession,
    receipts: &[(PutInput, pb::ObjectRecord)],
    voltags: &HashMap<Vec<u8>, String>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let tape_label = |tape_uuid: &Vec<u8>| {
        voltags
            .get(tape_uuid)
            .cloned()
            .unwrap_or_else(|| format_uuid(tape_uuid))
    };
    if args.json {
        let objects: Vec<serde_json::Value> = receipts
            .iter()
            .map(|(input, object)| {
                serde_json::json!({
                    "archive_path": input.archive_path,
                    "caller_object_id": object.caller_object_id,
                    "object_id": format_uuid(&object.object_id),
                    "size_bytes": object.logical_size_bytes,
                    // null when the object has no recorded content hash --
                    // not the hex of an empty byte string, which is "".
                    "content_sha256": object.content_sha256.as_deref().map(hex),
                    "body_format": object.body_format,
                    "copies": object.copies.iter().map(|copy| {
                        serde_json::json!({
                            "tape_uuid": format_uuid(&copy.tape_uuid),
                            // null when the label lookup failed; tape_uuid
                            // above always identifies the tape. Deliberate:
                            // an unknown label is not a UUID-shaped string.
                            "voltag": voltags.get(&copy.tape_uuid),
                            "tape_file_number": copy.tape_file_number.to_string(),
                            // Together with tape_uuid/tape_file_number and the
                            // object identity above, this makes each copy a
                            // complete canonical locator: the same fields the
                            // catalog and the daemon read path key on.
                            "first_body_lba": copy.first_body_lba.to_string(),
                            "pool_id": copy.pool_id,
                        })
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        let receipt = serde_json::json!({
            "session_id": format_uuid(&session.session_id),
            "target": target.describe(),
            "objects_committed": session.objects_committed,
            "bytes_committed": session.bytes_committed,
            "objects": objects,
        });
        let receipt = crate::with_capabilities(receipt);
        writeln!(out, "{receipt}").map_err(|error| error.to_string())
    } else {
        for (input, object) in receipts {
            for copy in &object.copies {
                writeln!(
                    out,
                    "{}  object {}  tape {} file {}{}",
                    input.archive_path,
                    format_uuid(&object.object_id),
                    tape_label(&copy.tape_uuid),
                    copy.tape_file_number,
                    if copy.pool_id.is_empty() {
                        String::new()
                    } else {
                        format!("  pool {}", copy.pool_id)
                    },
                )
                .map_err(|error| error.to_string())?;
            }
        }
        writeln!(
            out,
            "session {} closed: {} object{}, {} committed",
            format_uuid(&session.session_id),
            session.objects_committed,
            if session.objects_committed == 1 {
                ""
            } else {
                "s"
            },
            format_bytes(session.bytes_committed),
        )
        .map_err(|error| error.to_string())
    }
}

pub(crate) fn format_uuid(bytes: &[u8]) -> String {
    Uuid::from_slice(bytes)
        .map(|uuid| uuid.to_string())
        .unwrap_or_else(|_| hex(bytes))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
        ("B", 1),
    ];
    for (unit, scale) in UNITS {
        if bytes >= scale {
            return if scale == 1 {
                format!("{bytes} B")
            } else {
                format!("{:.1} {unit}", bytes as f64 / scale as f64)
            };
        }
    }
    "0 B".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn put_receipt_carries_discovered_endpoints() {
        let _guard = crate::OutputModeGuard::enter(crate::CliMode::Rem);
        let expected = crate::endpoint_json(&crate::capability_tests::endpoints());
        crate::OBSERVED_ENDPOINTS.with(|current| current.replace(expected.clone()));
        let args = put_args(vec![], "unused".into());
        let mut out = Vec::new();
        print_receipt(
            &args,
            &PutTarget::Pool {
                pool_id: "solo".into(),
                library_uuid: vec![],
            },
            &pb::WriteSession::default(),
            &[],
            &HashMap::new(),
            &mut out,
        )
        .unwrap();
        let receipt: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(receipt["observed_endpoints"], serde_json::json!(expected));
        assert_eq!(
            receipt["supported_endpoint_kinds"],
            serde_json::json!(["library", "standalone"])
        );
    }

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tonic::{Request, Response, Status, Streaming};

    /// A resume refusal must surface unchanged without waiting or a second open.
    #[tokio::test]
    async fn resume_refusals_are_not_open_retries() {
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        for detail in [
            "freeze parity tape journal: resume append error: journal recovery required: journal exposes 1 valid bundle(s) beyond its last checkpoint marker",
            "resume append error: parity journal has a committed prefix but checkpoint authority is empty",
            "resume append error: bounded parity terminal authority mismatch: checkpoint and sink prefixes differ",
            "resume append error: conflicting record claims drive bay is busy",
            "resume append error: conflicting media-readiness operation=00000000-0000-4000-8000-000000000001",
        ] {
            let status = Status::failed_precondition(detail);
            let mut output = Vec::new();
            let error = wait_before_open_retry(channel.clone(), &status, &mut output)
                .await.expect_err("resume refusal must not retry");
            assert!(error.message.contains(detail), "{error:?}");
            assert!(output.is_empty(), "refusal was reported as a wait or retry");
        }
    }

    // -- pure helpers -------------------------------------------------------

    fn touch(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn collect_inputs_walks_directories_sorted_and_relative() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        touch(&root.join("b/two.jpg"), b"two");
        touch(&root.join("a/one.jpg"), b"one");
        touch(&root.join("top.txt"), b"top");
        let mut warnings = Vec::new();
        let inputs = collect_inputs(std::slice::from_ref(&root), &mut warnings).unwrap();
        let suffixes: Vec<&str> = inputs
            .iter()
            .map(|input| input.archive_path.as_str())
            .collect();
        // Absolute inputs keep their (stripped) prefix; ordering and relative
        // structure are what this test pins.
        assert_eq!(suffixes.len(), 3);
        assert!(suffixes[0].ends_with("photos/a/one.jpg"), "{suffixes:?}");
        assert!(suffixes[1].ends_with("photos/b/two.jpg"), "{suffixes:?}");
        assert!(suffixes[2].ends_with("photos/top.txt"), "{suffixes:?}");
    }

    #[test]
    fn collect_inputs_rejects_archive_path_collisions() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("x/a.txt"), b"1");
        let mut warnings = Vec::new();
        let file = dir.path().join("x/a.txt");
        let error = collect_inputs(&[file.clone(), file], &mut warnings).unwrap_err();
        assert!(error.contains("collision"), "{error}");
    }

    #[test]
    fn collect_inputs_strips_absolute_prefix_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.bin");
        touch(&file, b"abc");
        let mut warnings = Vec::new();
        let inputs = collect_inputs(std::slice::from_ref(&file), &mut warnings).unwrap();
        assert!(!inputs[0].archive_path.starts_with('/'));
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("leading '/'")));
    }

    #[test]
    fn archive_path_refuses_parent_components() {
        let mut stripped = false;
        let error = archive_path_for(Path::new("a/../b"), &mut stripped).unwrap_err();
        assert!(error.contains(".."), "{error}");
    }

    #[test]
    fn parse_meta_rejects_reserved_and_duplicate_keys() {
        assert!(parse_meta(&["path=x".to_string()])
            .unwrap_err()
            .contains("reserved"));
        assert!(parse_meta(&["k=1".to_string(), "k=2".to_string()])
            .unwrap_err()
            .contains("twice"));
        assert!(parse_meta(&["novalue".to_string()])
            .unwrap_err()
            .contains("key=value"));
        let meta = parse_meta(&["k=v=w".to_string()]).unwrap();
        assert_eq!(meta["k"], "v=w");
    }

    #[test]
    fn choose_default_pool_needs_exactly_one() {
        let pool = |id: &str| pb::TapePool {
            pool_id: id.to_string(),
            display_name: String::new(),
            copy_class: String::new(),
            content_class: String::new(),
        };
        assert!(choose_default_pool(&[]).is_err());
        assert_eq!(choose_default_pool(&[pool("solo")]).unwrap(), "solo");
        let error = choose_default_pool(&[pool("a"), pool("b")]).unwrap_err();
        assert!(error.contains("a, b"), "{error}");
    }

    // -- fake daemon --------------------------------------------------------

    #[derive(Default)]
    struct FakeState {
        open_statuses: Mutex<std::collections::VecDeque<Status>>,
        records: Mutex<Vec<pb::ObjectRecord>>,
        /// Independently computed local wire facts; absent for streamed tests.
        expected_local_start: Option<pb::AppendCanonicalLocalObjectStart>,
        local_starts: Mutex<Vec<pb::AppendCanonicalLocalObjectStart>>,
        aborted: AtomicBool,
        fail_appends_containing: Option<String>,
        fail_abort: bool,
        /// Checkpoint omits objects whose caller id contains this marker,
        /// simulating an earlier auto-checkpoint having committed them.
        checkpoint_omits_containing: Option<String>,
        /// When set, open must arrive as a TapeTarget with this uuid+guard
        /// (instead of the default pool-target assertion).
        expect_tape_target: Option<(Vec<u8>, String)>,
    }

    struct FakeWriteSessions(Arc<FakeState>);

    const FAKE_SESSION: [u8; 16] = [9; 16];
    const FAKE_TAPE: [u8; 16] = [7; 16];

    #[tonic::async_trait]
    impl pb::write_session_service_server::WriteSessionService for FakeWriteSessions {
        async fn open_write_session(
            &self,
            request: Request<pb::OpenWriteSessionRequest>,
        ) -> Result<Response<pb::WriteSession>, Status> {
            let request = request.into_inner();
            assert_eq!(request.body_format.as_deref(), Some("rem-object-v1"));
            match (&self.0.expect_tape_target, request.target) {
                (None, Some(pb::open_write_session_request::Target::PoolTarget(target))) => {
                    assert_eq!(target.pool_id, "solo");
                    assert!(target.mount_if_needed);
                }
                (
                    Some((tape_uuid, guard)),
                    Some(pb::open_write_session_request::Target::TapeTarget(target)),
                ) => {
                    assert_eq!(&target.tape_uuid, tape_uuid);
                    assert_eq!(&target.required_pool_id, guard);
                    assert!(target.mount_if_needed);
                    assert!(!target.allow_unpooled);
                }
                (expected, other) => panic!("unexpected target {other:?} (expected {expected:?})"),
            }
            if let Some(status) = self.0.open_statuses.lock().unwrap().pop_front() {
                return Err(status);
            }
            Ok(Response::new(pb::WriteSession {
                session_id: FAKE_SESSION.to_vec(),
                ..Default::default()
            }))
        }

        async fn append_object(
            &self,
            request: Request<Streaming<pb::AppendObjectMessage>>,
        ) -> Result<Response<pb::ObjectRecord>, Status> {
            let mut stream = request.into_inner();
            let mut caller_object_id = String::new();
            let mut caller_metadata = HashMap::new();
            let mut hasher = Sha256::new();
            let mut size = 0_u64;
            let mut canonical_object_id = None;
            let mut declared_size = None;
            let mut local_start = None;
            let mut starts = 0;
            let mut messages = 0;
            let mut chunks = 0;
            let mut finishes = Vec::new();
            // `rem put` always hashes before it sends, so the fake holds it to
            // a digest actually being present rather than to an empty vec.
            let mut expected = None;
            while let Some(message) = stream.message().await? {
                messages += 1;
                match message.payload.unwrap() {
                    pb::append_object_message::Payload::Start(start) => {
                        starts += 1;
                        assert_eq!(start.session_id, FAKE_SESSION.to_vec());
                        caller_object_id = start.caller_object_id;
                        caller_metadata = start.caller_metadata;
                        declared_size = start.declared_size_bytes;
                        expected = start.expected_content_sha256;
                    }
                    pb::append_object_message::Payload::CanonicalStart(start) => {
                        starts += 1;
                        assert_eq!(start.session_id, FAKE_SESSION.to_vec());
                        assert_eq!(
                            start.source_replay_capability,
                            pb::SourceReplayCapability::ReplayFromStart as i32
                        );
                        caller_object_id = start.expected_caller_object_id;
                        canonical_object_id = Some(start.expected_object_id);
                        declared_size = Some(start.declared_size_bytes);
                        let digest = start
                            .expected_plaintext_digest
                            .expect("stored object start digest");
                        assert_eq!(digest.algorithm, "sha256");
                        expected = Some(digest.value);
                    }
                    pb::append_object_message::Payload::Chunk(chunk) => {
                        chunks += 1;
                        size += chunk.data.len() as u64;
                        hasher.update(&chunk.data);
                    }
                    pb::append_object_message::Payload::CanonicalLocalStart(start) => {
                        starts += 1;
                        assert_eq!(messages, 1, "local start must be first");
                        assert_eq!(
                            &start,
                            self.0
                                .expected_local_start
                                .as_ref()
                                .expect("expected local start"),
                            "local path, identities, size and digest"
                        );
                        self.0.local_starts.lock().unwrap().push(start.clone());
                        caller_object_id = start.expected_caller_object_id.clone();
                        canonical_object_id = Some(start.expected_object_id.clone());
                        local_start = Some(start);
                    }
                    pb::append_object_message::Payload::Finish(finish) => {
                        finishes.push(finish);
                    }
                }
            }
            if let Some(marker) = &self.0.fail_appends_containing {
                if caller_object_id.contains(marker.as_str()) {
                    return Err(Status::data_loss("injected append failure"));
                }
            }
            let (size, digest) = if let Some(start) = local_start {
                assert_eq!(starts, 1, "exactly one local start");
                assert_eq!(chunks, 0, "local start takes no chunks, even empty ones");
                assert_eq!(finishes.len(), 1, "exactly one local Finish");
                let digest = start.expected_plaintext_digest.expect("local digest");
                assert_eq!(
                    finishes[0],
                    pb::AppendObjectFinish {
                        session_id: start.session_id,
                        expected_content_sha256: Some(digest.value.clone()),
                        expected_content_digest: Some(digest.clone()),
                    },
                    "Finish must match local start"
                );
                (
                    start.declared_size_bytes,
                    digest.value.try_into().expect("SHA-256"),
                )
            } else {
                assert!(
                    self.0.expected_local_start.is_none(),
                    "expected a local start"
                );
                let digest: [u8; 32] = hasher.finalize().into();
                assert_eq!(declared_size, Some(size), "client-declared size mismatch");
                assert_eq!(
                    expected,
                    Some(digest.to_vec()),
                    "client-declared digest mismatch"
                );
                (size, digest)
            };
            let record = pb::ObjectRecord {
                object_id: canonical_object_id
                    .unwrap_or_else(|| Uuid::new_v4().as_bytes().to_vec()),
                caller_object_id: Some(caller_object_id),
                content_sha256: Some(digest.to_vec()),
                logical_size_bytes: Some(size),
                caller_metadata,
                body_format: Some("rem-object-v1".to_string()),
                ..Default::default()
            };
            self.0.records.lock().unwrap().push(record.clone());
            Ok(Response::new(record))
        }

        async fn checkpoint_session(
            &self,
            _request: Request<pb::CheckpointSessionRequest>,
        ) -> Result<Response<pb::CheckpointSessionResponse>, Status> {
            let records = self.0.records.lock().unwrap();
            let committed_objects: Vec<pb::ObjectRecord> = records
                .iter()
                .enumerate()
                .filter(|(_, record)| {
                    self.0
                        .checkpoint_omits_containing
                        .as_ref()
                        .is_none_or(|marker| {
                            !record
                                .caller_object_id
                                .as_deref()
                                .is_some_and(|id| id.contains(marker.as_str()))
                        })
                })
                .map(|(index, record)| pb::ObjectRecord {
                    copies: vec![pb::ObjectCopy {
                        tape_uuid: FAKE_TAPE.to_vec(),
                        tape_file_number: 100 + index as u64,
                        first_body_lba: 7 * index as u64,
                        pool_id: "solo".to_string(),
                        ..Default::default()
                    }],
                    ..record.clone()
                })
                .collect();
            let committed_copies = committed_objects
                .iter()
                .flat_map(|object| object.copies.iter().cloned())
                .collect();
            Ok(Response::new(pb::CheckpointSessionResponse {
                session: None,
                committed_objects,
                committed_copies,
            }))
        }

        async fn close_write_session(
            &self,
            _request: Request<pb::CloseWriteSessionRequest>,
        ) -> Result<Response<pb::WriteSession>, Status> {
            let records = self.0.records.lock().unwrap();
            Ok(Response::new(pb::WriteSession {
                session_id: FAKE_SESSION.to_vec(),
                objects_committed: records.len() as u64,
                bytes_committed: records
                    .iter()
                    .map(|r| r.logical_size_bytes)
                    .sum::<Option<u64>>()
                    .unwrap_or_default(),
                ..Default::default()
            }))
        }

        async fn abort_write_session(
            &self,
            request: Request<pb::AbortWriteSessionRequest>,
        ) -> Result<Response<pb::WriteSession>, Status> {
            // `rem put` always knows why it is aborting, so the reason must be
            // present on the wire rather than defaulted to an empty string.
            let reason = request.into_inner().reason;
            assert!(
                reason.as_deref().is_some_and(|reason| !reason.is_empty()),
                "rem put must state its abort reason, got {reason:?}"
            );
            if self.0.fail_abort {
                return Err(Status::unavailable("injected abort failure"));
            }
            self.0.aborted.store(true, Ordering::SeqCst);
            Ok(Response::new(pb::WriteSession {
                session_id: FAKE_SESSION.to_vec(),
                ..Default::default()
            }))
        }

        async fn get_write_session(
            &self,
            _request: Request<pb::GetWriteSessionRequest>,
        ) -> Result<Response<pb::WriteSession>, Status> {
            Err(Status::unimplemented("not needed by these tests"))
        }
    }

    /// Serve the fake over a unix socket on a background runtime; return the
    /// endpoint string and a guard that shuts the runtime down on drop.
    fn serve_fake(state: Arc<FakeState>) -> (String, tokio::runtime::Runtime, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("rem.sock");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _guard = runtime.enter();
            tokio::net::UnixListener::bind(&socket).unwrap()
        };
        runtime.spawn(
            tonic::transport::Server::builder()
                .add_service(pb::daemon_server::DaemonServer::new(
                    crate::capability_tests::DiscoveryDaemon,
                ))
                .add_service(
                    pb::write_session_service_server::WriteSessionServiceServer::new(
                        FakeWriteSessions(state),
                    ),
                )
                .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener)),
        );
        (format!("unix:{}", socket.display()), runtime, dir)
    }

    fn put_args(paths: Vec<PathBuf>, endpoint: String) -> PutArgs {
        PutArgs {
            paths,
            pool: Some("solo".to_string()),
            tape: None,
            drive: None,
            library: None,
            id: None,
            stored_object: false,
            in_place: false,
            stored_object_id: None,
            meta: Vec::new(),
            chunk_bytes: 8, // several chunks even for tiny test files
            no_wait: true,
            endpoint,
            json: true,
        }
    }

    fn run_put_blocking(args: &PutArgs) -> (Result<(), DaemonClientError>, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = daemon_runtime()
            .and_then(|runtime| runtime.block_on(async { put(args, &mut out, &mut err).await }));
        (
            result,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn put_streams_files_and_reports_committed_copies() {
        let state = Arc::new(FakeState::default());
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());

        let data_dir = tempfile::tempdir().unwrap();
        touch(&data_dir.path().join("in/a.txt"), b"alpha alpha alpha");
        touch(&data_dir.path().join("in/b.txt"), b"beta");
        let args = put_args(vec![data_dir.path().join("in")], endpoint);

        let (result, out, err) = run_put_blocking(&args);
        assert!(result.is_ok(), "{result:?}\nstderr: {err}");

        let receipt: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let objects = receipt["objects"].as_array().unwrap();
        assert_eq!(objects.len(), 2);
        assert_eq!(receipt["objects_committed"], 2);
        for (index, object) in objects.iter().enumerate() {
            assert!(object["archive_path"].as_str().unwrap().ends_with(".txt"));
            assert_eq!(object["body_format"], "rem-object-v1");
            let copy = &object["copies"][0];
            assert_eq!(copy["pool_id"], "solo");
            assert_eq!(copy["tape_file_number"], (100 + index as u64).to_string());
            // The receipt copy must be a complete canonical locator.
            assert_eq!(copy["first_body_lba"], (7 * index as u64).to_string());
        }
        // The fake hashed what it received and asserted it matched the
        // client's declared digest, so a passing run proves byte fidelity.
        assert!(!state.aborted.load(Ordering::SeqCst));
    }

    #[test]
    fn put_stored_object_uses_fail_closed_canonical_start() {
        let state = Arc::new(FakeState::default());
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());
        let data_dir = tempfile::tempdir().unwrap();
        let object_path = data_dir.path().join("bundle.rem-object");
        touch(&object_path, b"canonical object wire test");
        let object_id = Uuid::from_bytes([0x53; 16]);
        let mut args = put_args(vec![object_path], endpoint);
        args.id = Some("stored-bundle-53".to_string());
        args.stored_object = true;
        args.stored_object_id = Some(object_id.to_string());

        let (result, out, err) = run_put_blocking(&args);
        assert!(result.is_ok(), "{result:?}\nstderr: {err}");
        let receipt: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(receipt["objects_committed"], 1);
        assert_eq!(receipt["objects"][0]["object_id"], object_id.to_string());
        let records = state.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].object_id, object_id.as_bytes());
        assert_eq!(
            records[0].caller_object_id.as_deref(),
            Some("stored-bundle-53")
        );
    }

    /// T8 pins parser and direct-construction guards before any daemon RPC.
    #[test]
    fn in_place_requires_stored_object_in_argv_and_at_runtime() {
        #[derive(clap::Parser, Debug)]
        struct Harness {
            #[command(flatten)]
            args: PutArgs,
        }
        let error = <Harness as clap::Parser>::try_parse_from(["put", "--in-place", "some-file"])
            .unwrap_err();
        assert!(error.to_string().contains("--stored-object"), "{error}");
        let uuid = Uuid::from_bytes([0x61; 16]).to_string();
        let parsed = <Harness as clap::Parser>::try_parse_from([
            "put",
            "--stored-object",
            "--in-place",
            "--id",
            "t8-local",
            "--stored-object-id",
            &uuid,
            "some-file",
        ])
        .unwrap();
        assert!(parsed.args.in_place);
        assert!(parsed.args.stored_object);

        let mut args = put_args(vec![PathBuf::from("unopened")], "invalid endpoint".into());
        args.in_place = true;
        let (result, _, _) = run_put_blocking(&args);
        assert_eq!(
            result.unwrap_err().message,
            "--in-place requires --stored-object"
        );
    }

    #[test]
    fn in_place_refuses_multiple_arguments_and_a_directory_before_connection() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("only-file");
        touch(&file, b"single member");
        for (paths, expected) in [
            (
                vec![file.clone(), file],
                "--stored-object needs exactly one regular input file; got 2".to_owned(),
            ),
            (
                vec![dir.path().to_path_buf()],
                format!(
                    "--in-place takes exactly one regular file: {}",
                    dir.path().display()
                ),
            ),
            (
                vec![],
                "--stored-object needs exactly one regular input file; got 0".to_owned(),
            ),
        ] {
            let mut args = put_args(paths, "invalid endpoint".into());
            args.stored_object = true;
            args.in_place = true;
            let (result, _, _) = run_put_blocking(&args);
            assert_eq!(result.unwrap_err().message, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_place_refuses_non_utf8_before_connection() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'x', 0xff]));
        touch(&path, b"not a UTF-8 path");
        let mut args = put_args(vec![path.clone()], "invalid endpoint".into());
        args.stored_object = true;
        args.in_place = true;
        let (result, _, _) = run_put_blocking(&args);
        assert_eq!(
            result.unwrap_err().message,
            format!(
                "--in-place takes exactly one regular file: {}",
                path.display()
            )
        );
    }

    #[test]
    fn in_place_keeps_stored_object_guards_before_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("object");
        touch(&path, b"guard checks");
        for case in ["id", "object-id", "nil", "noncanonical", "meta"] {
            let mut args = put_args(vec![path.clone()], "invalid endpoint".into());
            args.stored_object = true;
            args.in_place = true;
            args.id = Some("t8-local".into());
            args.stored_object_id = Some(Uuid::from_bytes([0xab; 16]).to_string());
            let expected = match case {
                "id" => {
                    args.id = None;
                    "--stored-object requires an explicit --id matching the embedded caller id"
                }
                "object-id" => {
                    args.stored_object_id = None;
                    "--stored-object requires --stored-object-id"
                }
                "nil" => {
                    args.stored_object_id = Some(Uuid::nil().to_string());
                    "--stored-object-id must be a non-nil canonical lowercase UUID"
                }
                "noncanonical" => {
                    args.stored_object_id = args.stored_object_id.map(|id| id.to_uppercase());
                    "--stored-object-id must be a non-nil canonical lowercase UUID"
                }
                "meta" => {
                    args.meta.push("key=value".into());
                    "--meta cannot alter an already-built --stored-object"
                }
                _ => unreachable!(),
            };
            let (result, _, _) = run_put_blocking(&args);
            assert_eq!(result.unwrap_err().message, expected, "{case}");
        }
    }

    /// Compute expected wire facts directly from the test's bytes and spelling,
    /// then require the local Start and one matching Finish with zero chunks.
    fn assert_in_place_send(path: PathBuf, expected_path: PathBuf, bytes: &[u8]) {
        let object_id = Uuid::from_bytes([0x61; 16]);
        let digest = Sha256::digest(bytes).to_vec();
        let expected = pb::AppendCanonicalLocalObjectStart {
            session_id: FAKE_SESSION.to_vec(),
            declared_size_bytes: bytes.len() as u64,
            expected_plaintext_digest: Some(pb::Digest {
                algorithm: "sha256".into(),
                value: digest.clone(),
            }),
            expected_object_id: object_id.as_bytes().to_vec(),
            expected_caller_object_id: "t8-local".into(),
            local_source_path: expected_path.to_str().unwrap().to_owned(),
        };
        let state = Arc::new(FakeState {
            expected_local_start: Some(expected.clone()),
            ..Default::default()
        });
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());
        let mut args = put_args(vec![path], endpoint);
        args.stored_object = true;
        args.in_place = true;
        args.stored_object_id = Some(object_id.to_string());
        args.id = Some("t8-local".into());
        let (result, out, err) = run_put_blocking(&args);
        assert!(result.is_ok(), "{result:?}\nstderr: {err}");
        assert_eq!(*state.local_starts.lock().unwrap(), vec![expected]);
        let records = state.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].object_id, object_id.as_bytes());
        assert_eq!(records[0].caller_object_id.as_deref(), Some("t8-local"));
        assert_eq!(records[0].logical_size_bytes, Some(bytes.len() as u64));
        assert_eq!(records[0].content_sha256, Some(digest));
        let receipt: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(receipt["objects_committed"], 1);
        assert_eq!(receipt["objects"][0]["object_id"], object_id.to_string());
        assert!(!state.aborted.load(Ordering::SeqCst));
    }

    #[test]
    fn in_place_sends_local_start_and_finish_without_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.rem-object");
        let bytes = b"local object wire test spanning several streamed chunks";
        touch(&path, bytes);
        assert_in_place_send(path.clone(), path, bytes);
    }

    #[test]
    fn in_place_sends_relative_parent_components_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let bytes = b"relative local object";
        touch(&dir.path().join("bundle.rem-object"), bytes);
        let cwd = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for component in cwd.components() {
            if matches!(component, std::path::Component::Normal(_)) {
                relative.push("..");
            }
        }
        relative.push(dir.path().strip_prefix("/").unwrap());
        relative.push("sub/../bundle.rem-object");
        let expected = cwd.join(&relative);
        assert_in_place_send(relative, expected, bytes);
    }

    #[cfg(unix)]
    #[test]
    fn in_place_sends_symlink_spelling_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"symlink spelling must reach the daemon";
        touch(&dir.path().join("real"), bytes);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink("real", &alias).unwrap();
        assert_in_place_send(alias.clone(), alias, bytes);
    }

    #[test]
    fn tape_flag_requires_the_pool_guard() {
        #[derive(clap::Parser, Debug)]
        struct Harness {
            #[command(flatten)]
            args: PutArgs,
        }
        let uuid = Uuid::from_bytes([3; 16]).to_string();
        // Without --pool the parse must fail: the guard is mandatory.
        let error =
            <Harness as clap::Parser>::try_parse_from(["put", "--tape", &uuid, "some-file"])
                .expect_err("--tape without --pool must not parse");
        assert!(error.to_string().contains("--pool"), "{error}");
        // With the guard it parses.
        let parsed = <Harness as clap::Parser>::try_parse_from([
            "put",
            "--tape",
            &uuid,
            "--pool",
            "camera",
            "some-file",
        ])
        .expect("--tape with --pool parses");
        assert_eq!(parsed.args.pool.as_deref(), Some("camera"));
    }

    #[test]
    fn put_pins_a_tape_with_the_pool_guard() {
        let tape_uuid = Uuid::from_bytes([3; 16]);
        let state = Arc::new(FakeState {
            expect_tape_target: Some((tape_uuid.as_bytes().to_vec(), "solo".to_string())),
            ..FakeState::default()
        });
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());

        let data_dir = tempfile::tempdir().unwrap();
        touch(&data_dir.path().join("in/a.txt"), b"pinned payload");
        let mut args = put_args(vec![data_dir.path().join("in")], endpoint);
        args.tape = Some(tape_uuid.to_string());

        let (result, out, err) = run_put_blocking(&args);
        assert!(result.is_ok(), "{result:?}\nstderr: {err}");
        let receipt: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(receipt["objects"].as_array().unwrap().len(), 1);
        assert!(
            receipt["target"].as_str().unwrap().contains("pool solo"),
            "{}",
            receipt["target"]
        );
    }

    #[test]
    fn put_reports_true_disposition_when_abort_also_fails() {
        let state = Arc::new(FakeState {
            fail_appends_containing: Some("poison".to_string()),
            fail_abort: true,
            ..FakeState::default()
        });
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());

        let data_dir = tempfile::tempdir().unwrap();
        touch(&data_dir.path().join("in/poison.txt"), b"bad");
        let args = put_args(vec![data_dir.path().join("in")], endpoint);

        let (result, _out, _err) = run_put_blocking(&args);
        let error = result.unwrap_err();
        // The message must NOT claim the appends were discarded: the abort
        // failed, so the session is open and its appends are recoverable.
        assert!(error.message.contains("left open"), "{}", error.message);
        assert!(!error.message.contains("discarded"), "{}", error.message);
        assert!(!state.aborted.load(Ordering::SeqCst));
    }

    #[test]
    fn put_keeps_confirmed_receipts_when_one_object_cannot_be_verified() {
        // "early" objects are absent from the checkpoint response, as after
        // an auto-checkpoint. The catalog service is not registered on the
        // fake server, so the fallback lookup fails — the confirmed object's
        // receipt must still print, and the error must say "unknown", not
        // claim the object uncommitted.
        let state = Arc::new(FakeState {
            checkpoint_omits_containing: Some("early".to_string()),
            ..FakeState::default()
        });
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());

        let data_dir = tempfile::tempdir().unwrap();
        touch(&data_dir.path().join("in/early.txt"), b"first");
        touch(&data_dir.path().join("in/late.txt"), b"second");
        let args = put_args(vec![data_dir.path().join("in")], endpoint);

        let (result, out, _err) = run_put_blocking(&args);
        let error = result.unwrap_err();
        assert!(
            error.message.contains("1 of 2 objects confirmed"),
            "{}",
            error.message
        );
        assert!(error.message.contains("early.txt"), "{}", error.message);
        assert!(
            error.message.contains("commit state unknown"),
            "{}",
            error.message
        );
        let receipt: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let objects = receipt["objects"].as_array().unwrap();
        assert_eq!(objects.len(), 1, "confirmed receipt must survive");
        assert!(objects[0]["archive_path"]
            .as_str()
            .unwrap()
            .ends_with("late.txt"));
    }

    #[test]
    fn put_aborts_the_session_when_an_append_fails() {
        let state = Arc::new(FakeState {
            fail_appends_containing: Some("poison".to_string()),
            ..FakeState::default()
        });
        let (endpoint, _runtime, _dir) = serve_fake(state.clone());

        let data_dir = tempfile::tempdir().unwrap();
        touch(&data_dir.path().join("in/a.txt"), b"fine");
        touch(&data_dir.path().join("in/poison.txt"), b"bad");
        let args = put_args(vec![data_dir.path().join("in")], endpoint);

        let (result, _out, _err) = run_put_blocking(&args);
        let error = result.unwrap_err();
        assert!(error.message.contains("poison"), "{}", error.message);
        assert!(error.message.contains("aborted"), "{}", error.message);
        assert!(state.aborted.load(Ordering::SeqCst), "abort was not sent");
    }

    /// Exercise all open refusal exits over a real in-memory gRPC channel.
    fn scripted_open(statuses: Vec<Status>, no_wait: bool) -> (DaemonClientError, String) {
        crate::daemon_runtime().unwrap().block_on(async {
            let state = Arc::new(FakeState {
                open_statuses: Mutex::new(statuses.into()),
                ..Default::default()
            });
            let (client, server) = tokio::io::duplex(65536);
            let task = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(
                        pb::write_session_service_server::WriteSessionServiceServer::new(
                            FakeWriteSessions(state.clone()),
                        ),
                    )
                    .serve_with_incoming(tokio_stream::iter([Ok::<_, std::io::Error>(server)])),
            );
            let client = Arc::new(Mutex::new(Some(client)));
            let channel = tonic::transport::Endpoint::from_static("http://in-memory")
                .connect_with_connector(tower::service_fn(move |_| {
                    let client = client.lock().unwrap().take().expect("one connection");
                    async { Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client)) }
                }))
                .await
                .unwrap();
            let mut client =
                pb::write_session_service_client::WriteSessionServiceClient::new(channel.clone());
            let mut err = Vec::new();
            let error = open_write_session(
                channel,
                &mut client,
                &PutTarget::Pool {
                    pool_id: "solo".into(),
                    library_uuid: vec![1; 16],
                },
                no_wait,
                &mut err,
            )
            .await
            .unwrap_err();
            assert!(
                state.open_statuses.lock().unwrap().is_empty(),
                "all scripted requests consumed"
            );
            task.abort();
            (error, String::from_utf8(err).unwrap())
        })
    }

    fn marked_open_status(value: &'static str) -> Status {
        let mut status = Status::unavailable("torn suffix");
        status
            .metadata_mut()
            .insert("remanence-torn-tail", value.parse().unwrap());
        status
    }

    fn assert_open_sentence(error: &DaemonClientError) {
        assert_eq!(error.code, "unavailable");
        assert_eq!(error.message, "daemon returned unavailable: torn suffix. If the drive lost power during a write, `rem tape supersede-tail --tape-uuid <uuid> --ack-tape-uuid <uuid> --endpoint <endpoint>`, with the endpoint this command used (default `unix:/var/lib/rem/rem.sock`), inspects the tape's suffix at the committed boundary and reports what it finds.");
    }

    #[test]
    fn plr2a2b_p1_marked_open_skips_wait() {
        let (error, err) = scripted_open(vec![marked_open_status("inspect")], false);
        assert_open_sentence(&error);
        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn plr2a2b_p2_marked_open_no_wait() {
        let (error, err) = scripted_open(vec![marked_open_status("future-value")], true);
        assert_open_sentence(&error);
        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn plr2a2b_p3_marked_open_after_busy_retry() {
        let (error, err) = scripted_open(
            vec![
                Status::failed_precondition("drive bay 256 is busy"),
                marked_open_status("inspect"),
            ],
            false,
        );
        assert_open_sentence(&error);
        assert_eq!(err, "open found a busy drive bay; retrying once after 1s\n");
    }

    #[test]
    fn plr2a2b_p4_unmarked_open_unchanged() {
        for no_wait in [false, true] {
            let (error, err) = scripted_open(vec![Status::unavailable("torn suffix")], no_wait);
            assert_eq!(error.code, "unavailable");
            assert_eq!(error.message, "daemon returned unavailable: torn suffix");
            assert!(err.is_empty(), "{err}");
        }
    }
}
