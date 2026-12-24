# Changelog

Notable changes to Remanence and its published formats. The format
specifications carry their own revision histories; entries here are
per-release summaries.

## Unreleased

- Before a fresh append, the daemon now checks a finished plaintext REM-OBJECT
  in one read by comparing its framing with the deterministic writer's output.
  It rereads member payloads if the digest or framing differs, the source
  changes during the read, or it cannot verify the framing or file metadata.

- `rem archive build --map` accepts `--source-wait-secs N` to resume payload reads
  after a temporary share outage. All members share the allowance. Waiting is off
  by default. Successful builds that resumed report each outage in `source_waits`.

- `rem session list` shows which read and write sessions hold drives and
  whether they answer within `--busy-after` (default 5 seconds). After checking
  that the job has stopped, use `rem session close <SESSION_ID>` to release a
  responsive read session's drive. The command refuses write sessions and
  explains the risks of restarting `rem-daemon` to free the drive. If a read
  session fails to close, `rem get` now names its ID and both commands.

- `AppendCanonicalLocalObjectStart` stores a finished plaintext REM-OBJECT from
  the daemon's host through a hard link in its spool, without copying the file
  or taking receive-spool allowances. `[daemon] local_source_roots` defaults to
  empty; writable startup checks enabled roots for overlap and the spool's
  mount. Admission and write-time digest checks precede commit; the caller
  retains its source until `CHECKPOINTED`. `rem put --stored-object --in-place`
  hashes one regular file and sends its absolute path with no chunks.

- An empty `file_id` on `ReadObjectRange` and `ReadFile` returns exactly the
  bytes whose SHA-256 is the catalogue's recorded content hash of the object,
  and is refused with `FAILED_PRECONDITION` before any tape motion when the
  copy on the session's tape holds no such bytes. Three behaviours change for
  existing objects that have a content hash. An object appended as built
  (`AppendCanonicalPlaintextObjectStart`) with one member returns its stored
  bytes, where it returned the member. Such an object with several members is
  served, where a ranged read was refused and a whole read failed after sending
  member bytes. A copy whose representation is `encrypted` or `unknown` is
  refused, where a read was attempted. A whole read (`ReadFile`, or
  `ReadObjectRange` with both offsets zero) now hashes what it streams and ends
  with `DATA_LOSS` when the digest is not the content hash. Reads by `file_id`,
  and reads of objects without a content hash, are unchanged. The API reference
  describes the rule under "Reading an object with an empty file_id".
- A spool directory on a disk is limited by free space and no longer by
  memory. When `spool_dir` is on any filesystem but tmpfs or ramfs (decided
  on Linux, where the daemon reads the filesystem's kind), the daemon
  reserves no I/O memory for the spool, an object that declares its size has
  no 64 GiB cap, and an append is admitted when its declared size plus the
  new `[daemon] spool_disk_reserve` (default 1 GiB) fits in the filesystem's
  free space, less the bytes of other appends admitted and still arriving.
  Two refusals are new, both `RESOURCE_EXHAUSTED`, and after either the
  daemon leaves the write session open: `append spool has no room: ...` at
  admission, and `append spool is full: ...` when the filesystem or a quota
  fills while a chunk is written. The daemon names a disk spool, its free
  bytes and the reserve in one line at startup. A spool on tmpfs or ramfs
  keeps its rules and its texts.
- The entries a reader returns for a REM object no longer hold the `REMANENCE.pad`
  alignment filler; each entry keeps its other header records as before, and the
  reader still validates the filler record. Admitting a canonical object with many
  small members had held about one block of memory per member until the admission
  ended: about 5 GiB for 20,000 members at 256 KiB blocks.

## 0.3.0-rc.1

- The test build offers power-loss repair through `rem tape supersede-tail`
  on standalone drives and through the library daemon. A fresh preview lists
  the committed files at risk; confirmation requires the exact phrase,
  current state and statements for requested originals. Keep those originals
  and account for everything from the committed boundary C onwards: the
  rewrite discards that suffix and can put the saved stretch before C at risk
  if power fails again. The command reloads and verifies identity, writes one
  filemark, compares the stretch and proves end of data before releasing
  eligible fences. Unsafe or inconclusive cases refuse. After interruption,
  rerun for a fresh preview: it can repeat repair or finish proof and records
  without rewriting. See the [power-loss repair guide](docs/guide-power-loss-repair.md).
  Repair a torn tape before you finalize it.

## 0.2.0 — 2026-11-23

- Release builds remap source paths and run on Ubuntu 24.04. The workflow
  builds the four binaries twice in separate directories, stops publication
  if their SHA-256 digests differ, and checks the published release's
  checksums, attestations, tag signature and source commit. The installation
  guide describes rebuilding from the tag to compare binary digests.
- On a marked write-open refusal for a torn-tail READ, `rem put` preserves the
  admission diagnostic and adds route-specific inspection guidance. A failure
  during automatic finalization at write-open does not add the inspection sentence.
  For an initial eligible inspection response, `rem tape supersede-tail` reports
  an inspection, writes nothing to the tape, discards nothing and exits 1;
  `--confirm-supersede` is refused locally with `SupersedeInspectionOnly`.
  After an ordinary preview, if the probe before the sequence check finds an
  eligible torn tail, the server refuses with `SupersedeInspectionOnly`. If the READ first
  fails on the rescan after confirmation is validated, the caller gets admission's
  diagnostic. Both failures exit 1 without the eight-line inspection. Discarding
  this tail is not available in this release. The API carries `TornTailInspection`
  in response field 5, with empty `found` and confirmation text, `completed=false` and the inspected
  tape-log sequence; an eligible inspection refuses a wire confirmation.
- When the drive's identity generation changes during append admission's check
  of the tape end, the `tape identity invalidated` refusal carries an
  `; admission evidence:` clause. It reports `phase=probe` or `phase=restoration`,
  the returned error's kind, step target LBA, opcode, sense and timing, host
  status, host and accounted byte counts, and retained post-transfer evidence
  when present; missing values print `unavailable`. A probe error takes priority
  over a restoration error. Elapsed time prints as `proof_elapsed_ms` with
  `(probe start to returned error)` or `restoration_elapsed_ms` with
  `(restoration start to returned error)`. If neither phase returns an error,
  the clause is `; admission evidence: no probe or restoration error was returned`.
  A failure reported as `append suffix at LBA` returns before the identity
  check and keeps that diagnostic without this clause.

- `REM_TRACE=<directory>` enables a private command trace with timings, raw sense and read/write run summaries in public builds.

- SPACE now has its own 3,600 s command timeout; LOCATE and other command limits are unchanged.

- `rem tape inventory`, `rem tape verify`, `rem tape identify` and scan restore
  report a missing end-of-data mark. Inventory starts a structural walk with
  reason `end_of_data_not_found`; if the walk confirms the missing mark, its
  detail reports `end_of_data_mark=not_found` and `unresolved_from partition=P lba=L`
  (or `unresolved_from unavailable`), followed by `remaining tape unresolved`.
  When `SPACE(EOD)` reports the missing mark, default verification exits 1
  and prints `error: verification failed: no usable terminal index;
  end_of_data_not_found`. `--full` names the missing mark when
  `SPACE(EOD)` reports it or when a filemark-spacing failure reports it
  during the physical prefix walk, rather than reporting an incomplete
  verdict. Identify warns that
  the drive reports no end-of-data mark, that power loss during writing can
  cause this and that committed files remain readable; it points to
  `rem tape restore --scan --list` to inspect recoverable files, not the actual
  end. Scan restore reports `end_of_data_mark` (`present`, `not_found` or
  `not_reached`) and `unresolved_from` (null, or a position with numeric
  `partition` and decimal-string `lba`).

- `rem audit query` streams the library log's history; it no longer reads legacy
  `.remaudit` segments.

- Updated the bundled SQLite (rusqlite 0.41.1, libsqlite3-sys 0.39.1) for RUSTSEC-2026-0459; the minimum Rust rises to 1.89, the dependency's floor.

- Object writes work on drives that report medium type `0x00` in the MODE SENSE
  header when the Medium Configuration page positively reports rewritable media. Only write paths that need WORM state ask that page when
  the header is inconclusive; plain settings reads use the header alone.
- Both library and standalone `tape init` refuse WORM and unknown media before any
  media write, including blank cartridges.
- `rem diagnostics capture` saves a separate Medium Configuration reply and reports
  both WORM signals and their combined verdict in the manifest and result JSON.
  Conflicting signals are treated as WORM.

- Journal volumes now require a local ext3, ext4, XFS, btrfs, ZFS, f2fs or bcachefs
  filesystem, with mount lookup following reachable mounts and cross-checked by
  statfs. Mounts with write barriers or durable checkpoints disabled and ZFS
  no-flush switches are refused. The disk write-cache/FUA inspection is removed;
  durability relies on fsync. `rem doctor` shares the blocking `journal volume`
  check with `rem put` and adds an advisory `journal sync` row on ZFS.

- The catalog now uses one writable connection per state directory in each
  process, with its storage and behavior otherwise unchanged.

- Device failures are judged in one place from the drive's own completion,
  never from message text. A mounted or standalone write with an uncertain
  outcome after reaching the tape gets one fence, named for its cause; a
  durably named session tail keeps its existing recovery path. Failed pipelined
  or variable-length writes, and fixed reads whose position cannot be advanced,
  no longer keep their position.

- Failed fixed-block write batches return an uncommittable error with their
  sense; failed fixed read batches no longer keep their cursor. CHECK CONDITION
  without usable sense, or accompanied by a host or driver failure, is treated
  as unknown completion, so the library refreshes before trusting its view.
  A move refused with 3B/0E now reports an empty source.

- Each write session owns its parity epoch. Checkpoints commit objects within
  that session; clean close returns durable receipts, then writes the remaining
  sidecar and records `ClosedOut` and `SessionEnded`. The drive and tape stay
  held until that work ends. Following access waits, and no accumulator survives
  the session. The tape log records `SessionOpened` and the ending's dispatched
  tail, allowing proof of buffered-tail loss before reuse.
- The daemon reconstructs closeout and finalization work from native logs at
  startup and services due tapes without a client request. It limits media work
  to configured libraries and drives, with one attempt per library. Pool writes
  prefer eligible due tapes and rank parked tapes behind other fitting candidates.
  Capacity accounts for the sidecar, and seal-due tapes receive no further objects.
  The [closeout-debt guide](docs/guide-troubleshooting.md#closeout-debt) explains
  retries, wake conditions and the resulting robot motion.
- `rem catalog tapes`, live status and `rem top` show unprotected bytes, their
  original age, overdue state and worker refusals, including tapes outside
  drives. Unknown authority produces an error and unknown debt values. The list
  and one-shot status commands print complete responses before exiting 1 in that case;
  interactive status keeps running. `daemon.closeout_alarm_after_secs` controls
  the WARN `CloseoutOverdue` and audit `closeout_overdue` notification.
- `rem tape closeout <UUID>` and `Catalog.CloseoutTape` request idempotent
  closeout of one exact tape. Manual finalization refuses due closeout with
  `CloseoutRequired`. Retirement changes the offline catalog without checking
  closeout debt. Unload performs no parity work and leaves any debt due.
- Graceful shutdown ends sessions in parallel against the shared
  `daemon.shutdown_close_deadline_secs` deadline. No new drive command starts
  after expiry; issued commands settle before an ending records the tail when
  its outcome is known. Cartridges stay seated. Service stop timeouts must cover
  the [shutdown bound](docs/guide-troubleshooting.md#a-drive-stays-not-ready-after-a-daemon-crash).
  A durable receipt remains valid after projection or later host work fails.
- A tape held by finalization reports `Busy: tape is finalizing; watch operation
  <UUID>` with gRPC `ABORTED` and the `remanence-busy-operation-bin` trailer.
  A BUSY `FinalizeTape` reply names the operation in `detail`. Pool selection
  logs its closeout waits and skip reasons at INFO.
- Ordinary tail-discard confirmation requires the preview's tape-log sequence;
  stale confirmations that reach the sequence check return `TailPreviewStale`.
  Tracked, block-aligned readable crash fragments ending at physical EOD without
  a closing filemark use the v2 `TornPrefix` identity, the SHA-256 of their
  observed fixed-size blocks; a later
  named-suffix proof checks the block count and digest. Live endings retain
  object or sidecar identities.
  Abort, failed append and ingress timeout add no abandonment filemark; a durable
  live ending raises no automatic tape-I/O fence.
- A sealing session commits its finalization decision before replying and ends
  before terminal media work. Further appends return `SessionSealed`.
  `FINAL_PARTIAL_EPOCH` belongs only to a short sidecar following an accepted
  finalization decision; ordinary session closeout does not set it.
- Remanence captures and restores only `user.*` extended attributes. Namespace
  widening and full-fidelity options are not accepted, and wrappers apply no
  xattrs, ACLs or file flags. Restoring these would reapply one host's security
  policy on a different system.
- Host commit authority uses one per-tape log at
  `journal_dir/tapes/<lowercase-simple-uuid>.remtape`, for tapes with or without
  parity. The layout marker is `state_dir/authority-format`; the catalog schema
  is 26. Daemon startup, catalog rebuild and runtime commands refuse schemas 1
  through 25 in a current authority directory. A state directory from an earlier
  release with library or tape authority and no `authority-manifest.json` is
  refused by daemon startup, rebuild and direct state opens; use the declared
  reset. No authority importer is available.
  Old file names remain recognized for refusal and declared-reset archival;
  tape formats and media bytes are unchanged.
  See the [declared reset procedure](docs/guide-troubleshooting.md#authority-layout-refusals-and-declared-reset).
  `rem-debug tape-log inspect` reports log-tail damage. `rem-debug tape-log
  repair-tail` is refused with `TailRepairDeferred: repairing a tape-log tail is deferred; nothing was repaired or changed`
  before reading its flags. Restore the exact tape log from a copy.
  `rem rebuild-catalog-from-journals` rebuilds the projection from the library
  log and tape logs, preserving both logs. Append output carries `tape_log_sequence` and
  `tape_incarnation`; `journal_record_ordinal` is present and null.

- The field-test kit checks the changer not-ready wait on real hardware.
  `fieldtest/plan/magazine.env` runs `36-magazine-wait.sh`, which asks the
  operator to pull out one magazine, loads an allowlisted tape through the
  daemon, checks that live status shows the move waiting on the library, and,
  once the magazine is back, that the load completes and the tape returns home.
- The field-test kit can run without a remote session.
  `fieldtest/package-owner-run.sh` builds a package for the host owner to
  install read-only, then run as one unattended plan with `run.sh plan/<name>.env`.
  However a plan ends, it returns the allowlisted cartridges, stops the daemon
  and packs the evidence, and on a failure or signal it first captures read-only
  diagnostics. It refuses to start unless the allowlist is exactly the plan's
  barcodes and the library is the plan's. `FIELD_BIN_DIR` points the kit at
  binaries outside its home.
- The field-test kit refuses any payload write that would crowd its host. A
  shared spool filesystem must keep 150 GiB and 25% free and the kit 40 GiB or
  less; a dedicated loop-backed or tmpfs spool keeps 2 GiB free, and a tmpfs
  spool also keeps 64 GiB of RAM available. Run directories are removed on
  every exit path, including a signal sent to the script, and preflight sweeps
  stale ones. `fieldtest/RUNBOOK.md` lists the knobs.
- `rem drive unload --library <SERIAL> --bay <BAY> [--dest <SLOT>]` unloads a
  drive bay through the daemon and waits for completion. Without `--dest` the
  cartridge returns to its recorded source slot. The command reports that slot
  and exits 1 with the daemon's message on a refusal.
- A daemon changer move that fails because the library is transiently not
  ready (`02/3B/12` medium magazine removed, `02/04/01` becoming ready,
  `02/04/18` door open), or whose endpoint already reports exception `3B/12`,
  waits for the library instead of failing the client operation. The
  daemon polls with TEST UNIT READY, re-reads the source and destination once
  the changer and both elements are ready, and retries up to three times only
  when both are unchanged and the source barcode was known; a changed
  inventory refuses. The bound is the
  `[daemon] changer_not_ready_wait_seconds` (default 600, at most 3600,
  `0` refuses immediately). Daemon shutdown, a cancelled robotics or
  reconcile operation, and a write-open client that goes away during the load
  move end the wait. A wait that began before any MOVE and ends by its
  deadline or a stop sends no MOVE and reports `MoveError::NotReady`. The wait
  is logged, shown by `rem top`, and carried in the new live-status field
  `LibraryState.changer_wait`.

- `rem tape init` can erase a Remanence tape whose BOT UUID has no catalog
  row. Pass `--clobber-data
  --clobber-unknown-tape <UUID>` with the clobber confirmation; the UUID must
  equal the BOT UUID exactly. Adoption stays the default, and the
  `needs-explicit-rebuild` refusal gives both adoption and the override as
  runnable commands with the UUID filled in. A mismatch refuses and names both
  UUIDs. Committed copies in the catalog that still reference the BOT UUID also
  refuse. BOT is re-read just before the write and must still carry the named
  UUID. The override is rejected for dry-run and batch init and relaxes no other
  decision. The fresh identity's library-log `Reprovision` record carries the
  replaced BOT UUID. Standalone
  `rem tape init` has the same flag.

- Standalone and pool-selected writes share the drive actor.
  Archive-write errors keep the typed cause first and include the actor's
  additional recovery, fence-persistence, and checkpoint retry advice.

- Pool-selected `rem-debug archive write` uses the same in-process write
  actor on its actual library bay. Committed replay still avoids loading tape;
  locator output and the gated WOR checkpoint crash seam are preserved. The
  caller also takes the host device lock to coordinate with standalone use of
  the same drive. It leaves library calibration and restart recovery to the
  daemon. An open bay session refuses with `library endpoint <key> has open
  session <id>; run daemon recovery before archive write`, without raising a
  standalone fence. If automatic work or cleanup fails after an object commits,
  its locator is printed before the failure diagnostic and exit status 1.
  Typed write failures retain the direct writer's `PoolWriteError` text,
  including the `invalid pool write input:` prefix for WOR plan/hook failures.
  New adapter-only errors use their local diagnostic: device-lock acquisition,
  bay/retained-library identity, mount readiness, endpoint
  audit/admission, actor startup/stoppage, and owner cleanup failures have no
  direct-writer equivalent. In particular a failed ALLOW is reported as
  a write failure after the committed locator rather than only being logged.
  Archive-write diagnostic differences where the actor has no retained typed
  cause are:

  - Drive preparation adds `reverify drive state:`, `rewind before write verify:`,
    `tape identity:`, `rewind before write:`, `read drive config before write:`
    or `verify fixed-block write config:` to the underlying error.
  - Parity startup/resume adds `open parity tape journal:`, `freeze parity tape
    journal:`, `locate fresh parity BOT:`, `project fresh parity bootstrap:`,
    `locate parity checkpoint EOD:` or `restore parity append position:`.
  - Checkpoint failures name the batch and distinguish barrier, READ POSITION,
    position-proof mismatch, fsync with proven rollback, uncertain durable
    authority, and a durable journal awaiting SQLite projection. The actor's
    retry/reconciliation advice replaces the direct writer's lower-level error;
    checkpoint ordinal/count/file-number overflow diagnostics also use actor
    text without the old `invalid pool write input:` prefix.
  - Automatic terminal recovery reports `read automatic terminal-recovery
    drive config:`, an operator-owned finalization that must be retried with
    its original key, a write-protected tape, missing seal authority, successful
    terminal completion during open, or remaining terminal recovery. Terminal
    work after a checkpoint uses `read terminal-finalization drive config:`
    and reports a tape that became write-protected before finalization.
  - Actor session/admission, session closeout, audit and receipt-projection
    failures keep their actor diagnostics and recovery evidence. These describe
    the actor's state and cannot be faithfully converted to a direct-writer
    error by stripping a prefix. Daemon diagnostics are unchanged.

- Standalone `rem put`, `rem tape finalize` and `rem tape supersede-tail`
  run the daemon's write actor in process on the operator-mounted drive. Version
  skips, durable receipts and explicit recovery remain available. Init retains
  its own path. The adapter holds both the device lock and `state.lock`.
  A failed ALLOW or RELEASE at the end of a standalone write, finalize or
  supersede is reported as a failure.

- Test infrastructure: the chaos model separates buffered tape records from
  durable records, models power cuts and lost command responses, and supplies
  an in-memory file/directory model with torn writes and failed syncs. Checkpoint,
  parity, and audit journals use a shared durability seam with unchanged framing
  and sync order. Write-session crash tests check acknowledged bytes and append
  placement, exercise operator tail confirmation, and detect skipped barriers.
  The default durability suite samples crash choices at every cut; the full
  matrix runs as an ignored test. The tests record existing recovery refusals
  that omit the tape identity.

- Review-vector generation and scratch-tape drills move to the development-only
  `rem-dev` binary. `rem` and `rem-debug` report the replacement command;
  release archives and the field kit exclude `rem-dev`.

- Catalog caller ids resolve within a pool. Both object lookup requests accept
  `pool_id`, and `rem get --caller-id` accepts `--pool`. Unscoped ambiguous
  lookups refuse with the matching pool names.
- Unload and move check live element occupancy and volume tags. Inventory
  changes refuse motion and stop idle retries; failed moves refresh inventory.
- Catalog writers reserve SQLite write transactions before reading projection
  state. Rejected session opens release journal leases before replying. Catalog
  and journal lock refusals log at WARN with session context.

- The daemon starts with scoped tape-I/O fences and reports each fence in
  health, catalog tape lists, and live status. Recovery leaves fenced media
  untouched. `LibraryService.ReleaseTapeIoFence` and `rem tape quarantine release`
  sync release evidence before clearing the fence; retry and startup complete
  an interrupted release without duplicating evidence.

- Full verification offers `[verification] route = "one_pass"` in the daemon;
  the default remains `"walk"`. The one-pass route reads the terminal index
  first, then reads the protected prefix forward from BOT, measuring files at
  their filemarks. A clean pass returns the same complete verdict as the walk.
  An unsuccessful attempt falls back to a fresh walk, except on cancellation;
  tapes without protected data take the walk directly. Progress and diagnostics
  report the route, fallback reason and prefix I/O phase. Standalone full
  verification keeps the walk. The final parity-map read is shared, and recovery
  of retracted object observations uses batched reads.

- Media readiness resumes automatically after a transient load refusal and
  after startup reconciliation. Operator-cancelled waits and fences that need
  release remain under operator control. `rem tape wait-ready --resume <UUID>
  --endpoint <URI>` attaches to an existing readiness wait or robot load.
  Detached verification and manual finalization wait up to 15 minutes for a
  blocking drive to become ready, then retry. A stopped finalization attempt
  whose intent stays `FINALIZING` and operation stays open resumes under the
  same exact request key. A completion-unknown ending leaves its intent pending
  and needs operator recovery: a same-key retry is refused with
  `ClosedOperationRetry`, and a new key with `ALREADY_EXISTS`.
- Readiness waits end on shutdown or when their drive actor stops. Robot load
  operations publish completion after refreshing inventory and releasing the
  library, and include the durable readiness state and sense. A shutdown that
  leaves readiness resumable returns exit 10 from `rem tape wait-ready`.
  The field I/O tool waits through successive fences within one deadline and
  reports the remaining time and the fence that reaches the deadline.

- Write throughput: `append_staging_mode` defaults to `"overlap"`. Qualified
  large objects stream to tape through a memory ring while they arrive; the
  default minimum size is the configured ring capacity, 8 GiB. Admission needs
  a caller object ID, declared size, binding digest and replay capability.
  Smaller or unqualified objects use the spool and retain checkpoint batching.
  Spooling hashes the input once and checks its size before tape motion.
  Ring admission reserves the smaller of capacity and object size and refuses
  unavailable memory before receiving payload. Append and checkpoint replies
  retain committed receipts across pipelined checkpoints and renewal failures.
- Write throughput: parity encoding selects AVX2, SSSE3 or the portable routine
  at run time and logs the selected kernel at daemon startup. Releases run on
  x86-64 CPUs without AVX2, and encoded bytes remain unchanged. Per-object
  diagnostics report staging mode and reason, prefill lead, feed wait, prepare,
  transfer and tail timing, time in WRITE commands and host time between them.
  The field kit records these figures alongside its own measurements and safely
  shares its CSV output between concurrent callers.
- Checkpoint and finalization fixes: a deferred seal is recorded in the same
  journal fsync as its checkpoint and survives catalog rebuild. Terminal
  checkpoint replay also advances the protected ordinal. Finalization planning
  retains tape and drive reservations until its commands finish, even if the
  request is cancelled, and waits for media readiness. Disconnecting after
  durable acceptance leaves finalization running; an earlier disconnect allows
  the same idempotency key to plan again.

- Tape-position reporting includes the logical file identifier and its validity
  flags. Reads ending at a filemark or end of data credit only confirmed whole
  blocks, and an unknown logical position invalidates cached cursors.
  `rem-debug tape read-rate` reports `unconfirmed_boundary` when the transfer
  count cannot establish the boundary. The in-progress REM-PARITY specification
  permits a full verification in parts when every part validates a terminal
  replica and the report gives the first start and last completion times.

- Full tape verification runs as a watchable, cancellable daemon operation.
  `rem tape verify-index --detach` starts it and `--result <UUID>` fetches its
  retained verdict. Drive refusals name reservation holders; completed verdicts
  record catalog freshness and replay from the library log.

- Full verification reads each parity sidecar forward once, retains up to
  64 MiB of metadata, and applies the recovery acquisition to those blocks.
  Shards retain CRC observations only; unretained positions are read directly.

- `rem tape verify-index` waits for media readiness before retrying verification
  (`--ready-wait`, default `15m`; `0` returns the refusal). Standalone
  `rem tape verify --full` prints the I/O report and per-phase timing in JSON
  and human output. Incomplete verification exits 1 with facts in `result`
  instead of the error text, and this read-only command includes
  `result.active_fences`. `--ready-wait` bounds only the local watch; the daemon
  keeps its 9000 s readiness timeout after the command returns.

- `parse_wait_duration_arg` rejects overflowing durations instead of panicking,
  including for `rem tape wait-ready`.

- `remanence-crc` uses slice-by-8 CRC-64/XZ for all callers, including tape
  verification, sidecar and bootstrap writes, the library log and tape logs.
  `rem tape verify-index` uses reusable read buffers and physical-position
  lookups per run. `ReadRun` reuses its buffer across fills in the verification
  sweep, recovery, terminal-inventory and parity-map runs.

- `rem tape verify-index` reports per-phase and total elapsed time, time inside
  commands, slowest-command time and latency buckets in JSON, with phase timing
  lines in human output and `remanence_verify_diag` INFO events in the daemon.

- `rem` operates one manually loaded LTO drive directly, with no daemon and no
  changer. `rem setup` checks the host, finds the drive and saves its serial as
  `[home] drive_serial`. Home mode keeps configuration and state under
  `${XDG_STATE_HOME:-$HOME/.local/state}/rem` and refuses to run as root. The
  standalone verbs create pools; initialize, identify, adopt, verify, finalize
  and restore tapes; put, get and list files; and assign pools, record
  generations, rebind labels, import journals, clear the medium-removal guard
  and manage quarantine. A verb both routes share takes the standalone route
  with `--device`, or with a saved home drive when `/etc/rem/config.toml` does
  not exist and none of `--config`, `--endpoint` or `--library` is given;
  otherwise it takes the daemon route. A direct command binds the drive's `/dev/sgN` path to its authorized serial and
  refuses writes unless discovery proves that no changer owns the drive; a
  `[[standalone_drives]]` entry can pin known ownership but cannot override a
  changer's claim.
- Standalone `rem put` decides per file before writing. When the pool's newest
  committed version of an archive path has the same size, SHA-256 and
  representation, the file is reported as already stored, with the tape that
  holds it, and nothing is written; otherwise the file is written as a new
  version with a new object UUID. Each file gets a receipt (`written`,
  `already_stored`, `skipped_unsupported` or `refused`), and when the tape is
  full the summary names the next commands. A plaintext put over a newest
  version that is encrypted is refused unless `--allow-plaintext-copy` is
  given. `rem get` takes an object UUID or an archive path and selects an older
  version with `--version`. `rem list` shows catalogued paths, versions and
  tapes without a device.
- `rem tape restore` restores files from the loaded tape without the original
  catalog, using the terminal index or, with `--scan`, a walk from BOT.
  `--list` lists the tape's members without extracting anything, and `--path`
  restores the named members only, validated before anything is written.
  `rem tape adopt` records the tape's identity and nothing else.
- Restores set each file's recorded modification time once its content is
  validated, standalone and through the daemon; library-mode `rem put` sends
  each source file's modification time with its append. `rem get` stages under
  the destination (`<out>/.rem-staging-*`), never under `$TMPDIR`, removes the
  staging directory on success and on error, and reports and clears a leftover
  from a crashed restore.
- Every pool write and every finalization, through the daemon or standalone, is
  admitted against what is physically on the tape before its first block. The
  tape is read at the recorded end. Physical end of data passes when it is
  consistent with the authority being checked. An open session can recover a
  lone fixed-block fragment that ends at physical end of data without its
  closing filemark. A closed session can admit a tail that matches its
  recorded ending. An expected closeout sidecar, or its exact prefix, passes
  when it ends as the closeout proof permits. Data beyond that proved ending
  refuses the append, even a fragment or a filemark. An unrecorded complete
  object can refuse the write with `TailBeyondKnownState`, which closes the
  tape for writing. A contradiction with the recorded ending refuses with
  `SessionSuffixContradiction`. For an eligible ordinary suffix without a
  torn-tail READ, `rem tape supersede-tail`, standalone or through the daemon,
  returns the preview's findings to the operator without requiring confirmation;
  discard requires a typed confirmation and rescans before writing. The library
  log's `SupersedeTail` records a native reference, an optional session and
  digest, and a file count; an open session's tail identities are recorded in its
  native ending. Abandoning a pending batch adds no abandonment filemark.
- Initializing a cartridge that holds data, whether foreign, unrecognized or a
  retired Remanence tape, requires `--clobber-data` and the confirmation
  `CLOBBER <label>`, given as `--confirm-clobber "CLOBBER <label>"` or typed or
  piped on standard input. End of input without it is refused with a message
  that names the flag. This includes a retired cartridge that still carries its
  old data, which an earlier pre-release 0.2.0 build re-initialized without confirmation. Every
  initialization reads the Medium Partition mode page and refuses a partitioned
  cartridge, such as one formatted for LTFS, naming the `mt` command that makes
  it single-partition.
- On a standalone drive, an active tape-I/O fence blocks writes and leaves
  reads available: identify, get, verify and restore run and report the fence,
  and writes refuse a fence that names the loaded tape or the drive.
  `rem tape quarantine list` and `rem tape quarantine release` work in home
  mode.
- `rem archive recipient keygen` writes a private key file with mode `0600` and
  its slot-0 public recipient file, from the operating system's random source.
  It refuses existing output paths and a public path equal to the private one.
- A read reservoir whose minimum slabs cannot be locked in memory, because of
  the memory-lock limit or permissions, keeps them unlocked and continues
  rather than refusing the read. The first fallback in a process warns once
  with the limit, the slab size and the remedy, the daemon's startup warning
  says that reads fall back, and read diagnostics count locked and unlocked
  slabs. `rem doctor` reports the memory-lock limit as an advisory check that
  never blocks readiness.
- Discovery opens only the SCSI nodes that sysfs reports as tape drives or
  medium changers. Other nodes are reported for information and do not make
  discovery incomplete. Discovery reports unattached drives with their
  ownership and says whether enumeration was complete.
- `rem doctor` prints a readiness checklist with fixes and exits non-zero when
  the host is not ready. `rem drives` lists discovered endpoints, and
  `rem diagnostics capture --out <FILE.tar>` collects what a hardware report
  needs without reading tape data or positioning media. These three read the
  catalog without taking the state lock. Every standalone flag has help text,
  and both parsers accept `--dest` for `--out`, `--tape-uuid` for `--tape` and
  `--ack-tape-uuid` for `--acknowledge-tape`. Standalone finalize needs only
  `--acknowledge-tape`: the reason defaults to a fixed text and the
  idempotency key to a UUIDv5 of the tape. A retry must explicitly repeat the
  original `--reason` and `--expected-pool`; the default pool is read from the
  catalog at each attempt. Matching retries resume an open operation or
  deduplicate a sealed success.
- The catalog records an operator label's provenance, the cartridge generation
  with its source (measured from the drive's density code, read from the label,
  or set by the operator) and each tape's pool-assignment history,
  independently of library identity, and it audits label rebinding. The
  catalog is a rebuildable projection of native tape logs and the library log.
- Layer 5 contract: the `Catalog` service gains `SupersedeTail`.
  `HealthResponse` and `VersionResponse` carry `supported_endpoint_kinds`,
  `daemon_capabilities` and `observed_endpoints`. `FileRecord` and
  `AppendObjectStart` carry an optional `mtime`. `CartridgeFacts` gains
  `generation_source`, and its `cartridge_generation` is proto3 `optional`:
  absent means the generation is unknown, where an earlier pre-release 0.2.0 build sent an empty string to
  mean "derive from the voltag". Existing field numbers are unchanged.

- READ and WRITE completions take the transferred count from valid sense data
  when the kernel reports no residual for a check condition, as some host
  adapters do: bytes for a variable-length transfer, blocks times the block
  size for a fixed-block one, clamped to the request. A nonzero kernel residual
  stays authoritative. On such hosts this is what lets physical end of data be
  recognized; without it, end of data reads as an I/O failure, and append
  admission and the catalog-less recovery report refuse the tape. The
  corrected count is carried by the public
  `TapeIoError::CheckConditionWithResidue` variant, which library error
  matchers must accept, and the error message gives both counts.
- Overlap-mode writes (`append_staging_mode = "overlap"`) to a newly
  initialized tape succeed from the first object. The overlap writer's position
  bookkeeping and the staged sink's IMMED filemark cursor count filemarks; in
  earlier pre-release 0.2.0 builds they did not, and the first object failed.
- An encrypted object that closes in a parity tape's first epoch records its
  parity state. In earlier pre-release 0.2.0 builds closing such an object failed.
- When a catalog rebuild keeps a tape's committed-file watermark but loses the
  rows at a checkpoint's exact boundary, checkpoint replay repairs that prefix,
  including its last file, rather than treating it as a new append.
- Refusals that come from the library's media-readiness serialization name
  it. While a drive has an active media-readiness fence, robot moves in its
  library are refused, so an open that needs the robot fails with the fence's
  operation id even when other bays are idle, and the refusal says so.
  `ResumeMediaReadiness` on a fenced drive that another caller holds returns
  `<drive> is busy: another caller holds this drive while media-readiness
  operation <id> is unresolved ...` instead of a bare busy drive. The
  `OpenWriteSession` and `ResumeMediaReadiness` proto comments and the write
  path in the architecture overview document bay selection and this
  serialization. Bay selection and admission behaviour are unchanged.
- Readiness waits send one SSC LOAD when a drive answers NOT READY /
  INITIALIZING COMMAND REQUIRED (`02/04/02`) for a cartridge that changer
  inventory places in it, then keep polling. Daemon readiness operations,
  startup reconciliation, load waits and `rem tape wait-ready --wait` all do
  this. The operation records the attempt before the LOAD and sends no second
  one until the drive reports ready. A cartridge left unthreaded by a daemon
  killed between unload and move can become ready after this LOAD. Library code
  that matches
  `MediaReadinessWaitEvent` must accept the `InitializingLoad` and
  `InitializingLoadFailed` variants.
- A graceful daemon stop keeps a cartridge's SSC UNLOAD together with
  its move home. The pair runs on a task that owns the bay reservation, so a
  cancelled eviction request still finishes the move. Idle and eviction
  dismounts do not start once shutdown has begun, and SIGHUP starts the same
  graceful shutdown as SIGTERM instead of ending the process. A hard kill
  between the two commands or a failed changer move after a successful UNLOAD
  leaves the cartridge unthreaded.
- `rem tape quarantine list` and `show` name the drive's not-ready reason:
  the last sense and its name, such as `sense=02/04/02 (initializing command
  required)`. The JSON adds `last_sense` and `last_sense_name`; existing
  fields are unchanged. Fence refusals, daemon logs and `rem put` readiness
  progress carry the same reason.

- Tests that issue live SCSI commands run only with `REM_TEST_LIVE_SCSI=1`;
  otherwise device open and enumeration refuse inside test binaries and their
  children.
- The field-test kit (`fieldtest/`) follows the current command line: confirmed
  clobber, generated recipient keys, and whole-object extraction in the
  multi-object leg. It captures read-only diagnostics for a library window,
  skips barcodes its init script has already initialized, re-threads a drive
  left not ready before draining, and waits a minute for a graceful daemon
  stop. Bring-up stops the daemon before it kills the daemon's tmux session, so
  the shutdown messages are captured. It refuses to start the daemon when
  the locked-memory limit it would inherit is below 1 GiB and not unlimited
  (`FIELD_ALLOW_LOW_MEMLOCK=1` overrides), and when the configuration uses
  serial append staging (`FIELD_ALLOW_SERIAL_STAGING=1` overrides for a
  comparison run); the generated configuration sets
  `append_staging_mode = "overlap"`. The write and read benchmarks record the
  daemon's drive-side rates from its diagnostics beside the kit's own figure,
  which spans the whole client call. `remfield-io` reads committed placement
  from the catalog after a session closes.
- Release binaries are statically linked against musl and run without a
  Rust toolchain or a particular C library version.
  `remanence-<version>-x86_64-unknown-linux-musl.tar.gz` holds `rem`,
  `rem-debug`, `rem-daemon` and `rem-recover` with the README and `docs/`, and
  replaces `remanence-x86_64-linux.tar.gz`. The release workflow runs the
  unpacked binaries before it publishes, and a manual run on a branch builds an
  unpublished preview. `docs/guide-install.md` covers installation and host
  setup.
- Dependencies: `rustls` 0.23.46 for RUSTSEC-2026-0346, RUSTSEC-2026-0347,
  RUSTSEC-2026-0348 and RUSTSEC-2026-0349; `rustls-webpki` 0.103.16 for
  RUSTSEC-2026-0382; `ctutils` 0.4.4 for RUSTSEC-2026-0385.
- Documentation: the standalone-drive guide walks a first physical tape in the
  order a newcomer needs it, from building and finding the drive to recovering
  without the catalog and what to keep besides the tape, and it covers
  LTFS-formatted cartridges, locally generated keys and confirmed clobber.
  `docs/status.md` has a tested-hardware table, names the diagnostics capture
  to attach to a hardware report, and lists the limitations found in field
  testing.

- Pre-release history: added an earlier release workflow that builds prebuilt Linux binaries (`remanence-x86_64-linux.tar.gz`, `rem-recover-x86_64-linux-musl.tar.gz`, `SHA256SUMS`) with build provenance attestation. No release made with it was published.

- Wording pass over the REM-PARITY text that the recent clarifications touched.
  No requirement changes. Section 17 opens with the damage matrix as it now
  stands and treats its first 25 cases as history, and [open-items record](specs/in-progress/records/rem-parity-1-open-items.md) item TT-2
  drops the two reference gaps that are now closed.
- Added the Implementation Guide checks to CI. `tools/check_guide.py` verifies
  that every quotation the Guide attributes to a specification section is
  verbatim in that section, that no capitalised requirement keyword appears
  outside a quotation, that every title citation names an existing heading, and
  that every REM-OBJECT, REM-ENCRYPT and REM-PARITY section citation in `docs/`
  resolves. `make check-guide` runs it locally.
- Implementation Guide revision 6. Section 7.3 quotes REM-PARITY §2.2's
  definition of a full verification. New section 10.9 gives one acquisition for
  a sidecar's index, in the order §13.3 sets, and what a Verifier does when no
  index validates. New section 10.10 explains why a tape with intact replicas
  can still be walked, and why a replica conflict is not walked.
- Operator documentation follows the specifications as they now stand. Two new
  pages, `guide-full-verification.md` and `guide-damaged-tapes.md`, explain what
  a full verification reads and reports, and walk an operator from what they see
  to what it means for each kind of damage. The reference pages, the glossary
  and the import and recovery guide are corrected to the same text.
- Code comments and test descriptions in the parity, library and CLI crates and
  in `verif/parity-state` now describe REM-PARITY as it stands. No behaviour
  changes.
- A bootstrap refused under supplied values now renders as `bootstrap refused:
  <reason>`, with the reason §8.4 gives for that row, instead of "filemark map
  could not be reconstructed". A bootstrap read from tape that records drive
  compression now says so, instead of telling the operator to change a drive
  setting that does not matter for reading. The error classifications are
  unchanged. `DriveCompressionEnabled` gains a context field, which changes the
  variant's shape in `remanence-parity`'s public API.
- `rem tape verify-index --json` now carries `protected_content_findings` in
  both envelopes (verified and recovery-required): one object per finding, with
  its kind, its address (or null) and its detail. REM-PARITY §2.2 requires a
  Verifier to report each failed block or shard by its address, and the JSON
  form gave only counts. The schema name is unchanged and the key is additive. A
  result whose only degradation is protected content is now accepted as verified
  and not complete; validation rejected it before.
- A full verification now reports nonzero trailing fill after the bootstrap's
  payload (REM-PARITY §8.1). The finding leaves the tape not complete and does
  not change Reader acceptance; a bootstrap read on supplied values is not
  reported as a fill failure, and the API carries the finding under the existing
  `PrefixDamage` kind. `rem tape recovery-report` now performs terminal
  discovery first, through the same library entry as the API, and walks only
  when discovery produces no inventory; when discovery succeeds it no longer
  lists the walk's prefix damage, which a full verification reports.
- REM-PARITY clarifications. The text now states what the reference and the
  pinned vectors already did: bootstrap discovery with supplied values, which
  footers supply a layout, the walk's measurements and classification ladder,
  the preconditions and order of the directory-assisted rescue, what makes a
  final ParityMap valid, and what a full verification reports. [open-items record](specs/in-progress/records/rem-parity-1-open-items.md) item
  TT-2 records the limits that follow. Three points were decided. A structural
  artifact after the exact terminal suffix is not an Object of any inventory
  (§12.6). A footer whose magic matches commits a tape file to its control type
  even when the head is readable and no head rung parses it (§12.3). A no-parity
  bootstrap must omit the parity scheme record, and one that carries it is
  `BootstrapParse` (§8.2, §8.4, §15). The reference follows: the bootstrap
  parser, validation, salvage and Writer share one no-parity rule, and the
  Verifier reports an unreadable or invalid ParityMap copy or footer, which
  leaves the tape not complete (§2.2). No tape byte changes.
  `ProtectedContentFindingKind` gains `PARITY_MAP`.
- The damage cases' fault maps now state every byte a text-only Reader needs to
  build the damaged tape: a foreign record states its fill, and the
  second-edition replica of `e3-07` states, per record, its role, its base
  record and each replaced field, and at file level its ordinal, edition,
  planned position, end of data and layout tuples. No tape byte or digest
  changes, and the damage executor checks that the stated fields reproduce the
  bytes and refuses unknown keys. The second implementation decides `e3-07` from
  the text: `BotStructuralRecoveryRequired`, within the outcomes the expectation
  permits.
- Sidecar acquisition and the tail rescue now follow REM-PARITY §9.1 and §13.3.
  A valid footer decides; otherwise an available directory entry decides by
  canonical metadata hash; otherwise the tail copy at H + S·m is read, and a
  valid tail that differs leaves the epoch's metadata unavailable. The directory
  rescue after a valid footer is removed. When no copy can be used the error is
  `SidecarMetadataUnavailable`, and `SchemeMismatch` is reported only for a
  usable copy. When the footer and primary have failed and no final ParityMap
  validates, a Recoverer now rescues the tail copy from a map whose rows come
  from a validated terminal replica, at H = (total − 1 − P) / 2. A walked map
  does not qualify. The walk (§12.3 item 6) no longer aborts when a tail copy
  disagrees with the footer; it falls through.
- The Verifier now performs the full verification REM-PARITY §2.2 defines. It
  reads every sidecar's primary, tail and footer, reports divergence as
  `SidecarParse` and damaged copies as findings, and reads every protected data
  block and parity shard, reporting each failure by address. Damage before the
  terminal suffix keeps the terminal route when the walked prefix agrees with
  the replica's rows. A tape with any finding is never reported complete.
  Terminal verification results gain the `ProtectedContentFinding` message and
  the `ProtectedContentFindingKind` enum; `remanence-parity` gains the
  `verify_protected` module, `MapSource`, `scoped_map_from_terminal_replica` and
  the `TailCopyNotRead` copy health.
- Recorded values in the CBOR a Reader accepts are now treated as exact integers
  (REM-PARITY §2.4). A recorded value, position, count or ordinal is rejected
  only when its exact value does not fit, and a compared value is compared
  exactly; a host limit is the new `ImplementationLimit` error. Commit-record
  values that do not fit are `ResumeAppend`. A device position that does not
  fit, goes backwards or differs after LOCATE is `TapeIo`, in every raw adapter,
  and the block-source adapter no longer saturates. Records of the wrong length
  (§3.5) are invalid control candidates or erasures in the Reader roles, never
  `TapeIo`, and a caller buffer smaller than one block is `ReadBufferTooSmall`.
  The Resumer refuses a committed final ParityMap, including through the legacy
  planner. Map position validity (§7.2) is one accumulation shared by the
  filemark map and replica payload validation. `remanence-parity` gains
  `ParityError::ImplementationLimit`, `mapping::{EpochDataShard,
  stripe_data_shard_in_epoch, unprotected_ordinals_within_one_epoch}` and
  `raw::{FixedRecordRead, read_fixed_record, classify_fixed_record,
  wrong_record_length}`.
- The damage matrix now holds 57 cases, 55 pinned; `parity-map-and-sidecar` and
  `e1-07` are the two that are not (`tape-images/cases/`, REM-PARITY §17). It
  grew from the first 25 cases in three groups: fifteen cases (`e1-01` to
  `e1-15`) judging the first record with supplied values, ten (`e2-01` to
  `e2-04` and `e2-08` to `e2-13`) on wrong-length records, sidecar acquisition
  and the walk, and seven (`e3-01` to `e3-07`) on the walk after damage to or
  beside the terminal suffix. An overlay, `expected-e4.json`, gives the tail
  rescue's outcome for `parity-map-and-sidecar` and what a Verifier reports for
  14 cases, and every case carries a full-verification observation. The four
  selection conflict rows were rebuilt as second-edition replicas, and the image
  source now reports a LOCATE past its last record as end-of-data. Resume
  vectors `e2-05` to `e2-07` and the erratum file that overrides named
  observations of the frozen negative files came with them. The second
  implementation decided every case, and its records show no disagreement with
  the expected outcomes except on questions the specification leaves open. Its
  records state an agreement count only for the first 25 cases (23 of the 24
  pinned, below); none is stated for the 57, and none is claimed.
- `MUTATIONS.tsv`, the table of hostile terminal-index mutations, gains a `section15` column: the
  REM-PARITY §15 error each row requires. An author working from the specification text wrote these
  names from byte-level descriptions of the mutations, without the reference or its verifier
  (`mutation-section15.json`). The workspace tests run every row through the reference. 41 rows match,
  9 are informative (the text permits more than one name, or the reference records no typed failure),
  and none disagrees.
- The second implementation of REM-PARITY generation 2 now decides the negative cases. It decided
  them under opaque ids with every expected outcome withheld, and it disagrees with none of the
  text-written expectations (`NEGATIVES-COMPARISON.md`). Its Reader now uses checked arithmetic
  wherever it combines values read from the tape.
- Added review-only negative vectors for REM-PARITY generation 2
  (`fixtures/rem-parity-terminal-index-draft/tape-images/negatives/`).
  - **Cases.** There are 58 cases and 48 single-rule variants covering the sidecar, the ParityMap, the
    bootstrap, the terminal replicas and separation extents, and overflow in each size and location
    formula. Their expected §15 errors were written from the specification text before any executor
    existed.
  - **Pinning and execution.** The image generator resolves each mutation against the real bytes and
    pins the result by digest. The workspace tests run every case through the production parser,
    validator or Recoverer.
  - **Fixes.** The vectors found four reference defects, now fixed:
    - a sidecar header whose total block count was 0 skipped every layout check;
    - the parity-block locator could overflow, panicking in debug builds and wrapping in release;
    - the Recoverer reported an implementation defect (`Invariant`) for a sidecar range longer than
      S × k recorded on the tape;
    - an overflowing commit record did the same in the Resumer.
  - **Behaviour now.** In the Recoverer, a sidecar that has no valid copy makes its epoch
    metadata-unavailable, and a valid copy that disagrees with the map is a `SchemeMismatch`. The
    Resumer case is now a `ResumeAppend`.
- The second implementation of REM-PARITY generation 2 gains a `resume`
  command. It decided the eight portable resume cases under opaque ids, before
  reading the resume expectations or the reference's resumed tapes. All eight
  agree with the pinned expectations. Both accepted resumes reproduce the
  reference's resumed tapes byte for byte, and each equals one uninterrupted
  session. It found seven more places where §14 is silent, including where a
  Resumer learns the parity scheme. CI now re-runs the resume decisions.
- Resume refusals now follow REM-PARITY §14 and §3.4. The resume path reports
  `ResumeAppend` for a prefix that breaks §14's rules, and for commit records
  that are missing, conflict, or are incomplete or ambiguous. It keeps the
  journal's own diagnostic in the message. Before this, some of these cases
  surfaced as journal or state errors. Operational I/O failures keep their own
  errors. A resume refusal now reaches clients as `FailedPrecondition` instead
  of `Internal`, and no client retries it. A reattach at a checkpoint boundary
  now refuses a damaged or unreadable journal before touching the tape, instead
  of carrying on. At shutdown, a write session's checkpoint failure is now
  reported instead of being dropped.
- Added review-only resume vectors for REM-PARITY generation 2
  (`fixtures/rem-parity-terminal-index-draft/tape-images/resume/`). There are
  two accepted resumes, one at W = T and one at W < T. The W < T resume
  rebuilds the open epoch from the tape, and its sidecar equals the one an
  uninterrupted session writes. There are also six refusals and a
  commit-record case. The expected outcomes were written from the text before
  the executor existed. The resumed tapes are pinned by digest.
- Added a second, independent implementation of REM-PARITY generation 2
  (`tools/rem_parity_second_implementation.py`). Its author wrote it from the
  specification text without reading the reference implementation. It
  re-derives every pinned candidate byte from the recorded inputs: the six
  tape images, the six terminal profiles, the maximum artifacts, the
  Object-row extension slots and the million-row stream. All 146 comparisons
  match. It also decided the first batch of 25 damage cases before seeing any
  expected outcome, under opaque case ids. Of the 24 pinned cases in that
  batch, 23 agree. The remaining case, a lost filemark that merges an
  Object with its sidecar, turns on a question the text leaves open, and is
  recorded as such. Its findings, including 29 places where the text is
  silent or ambiguous, are in
  `fixtures/rem-parity-terminal-index-draft/second-implementation/`. CI
  rebuilds everything and re-decides every case.
- Added review-only full-tape candidates for REM-PARITY generation 2
  (`fixtures/rem-parity-terminal-index-draft/tape-images/`). There are six
  tape images: Appendix A.4's minimal tape, a short epoch, two epochs, a
  second edition, and two unfinalized tapes that stop in a torn tail. The
  first batch of damage cases has 25, each of which makes stated records
  unreadable or removes a filemark. One builder regenerates the images from recorded inputs,
  and `MANIFEST.tsv` pins the size and SHA-256 of every tape file; no image
  bytes are checked in. Each case's expected outcome was written from the
  specification text, not taken from the reference. The workspace tests run
  every case through the production Scanner, BOT walk, Recoverer and Verifier.
  Of those 25 cases, 24 are pinned. The remaining one, whose outcome the text
  did not yet decide, is reported but not asserted. The entry at the top
  extends the matrix.
- The Recoverer can now rescue a parity sidecar whose primary header and
  footer are both unreadable, by finding its tail copy through the sidecar
  epoch directory of the tape's final ParityMap (the directory-assisted
  rescue; the sidecar acquisition entry above gives the order now in force
  and the second rescue, from the terminal index). Before, the directory was never attached on a generation-2 tape,
  so the rescue could not run. It works both when the inventory comes from a
  terminal replica and after a BOT walk. After a walk, a file is taken to be a
  sidecar only when the reconciled map matches the ParityMap's recorded
  digest.
- A tape whose BOT bootstrap is unreadable can now be read when its tape
  UUID, block size and parity scheme are supplied out of band.
  `rem tape recovery-report` takes `--tape-uuid`, `--block-size` and
  `--scheme` (`k,m,S` or `none`), all three together; the daemon's inventory,
  index verification and reconcile paths use the request's tape UUID and the
  catalog's block size and scheme. A first block counts as unreadable only
  for genuine damage; a readable bootstrap whose checksummed fields disagree
  with the supplied values, or that records drive compression, is refused.
  Results say when the supplied values were used. Scans without these values
  behave as before.
- A Sealer now refuses recipients given out of slot order and a recipient whose
  epoch id is all zero, both with `InvalidInput`, before it draws any key
  material, on the production and the deterministic sealing paths alike.
  Readers are unchanged. The candidate supplement gains the two cases.
- Added a review-only candidate supplement for REM-OBJECT and REM-ENCRYPT
  (`fixtures/rem-object-supplement-draft/`): a Sealer refusing two recipients
  that share an epoch id, an envelope whose metadata hides a negative integer
  under an unknown key, and its valid control. Every case records all of its
  inputs, runs in the Rust harness and in the independent verifier, and is
  pinned by the set's `MANIFEST.tsv`. Its README maps each pinned-archive
  case's section pointer to the section that now describes it. The pinned
  archive is unchanged. The independent verifier now checks the REM-ENCRYPT
  metadata profile everywhere in the metadata, including under unknown keys.
- Recorded the writer's identity consistently in the diagnostic keys. Every
  bootstrap now carries the software (key 3) and the time it was written
  (key 4). The terminal ParityMap carries the software and time at which the
  tape's finalization was planned (keys 6 and 7), and the terminal edition
  names the same software and time. The pair is captured once, before
  planning, and kept in the persisted plan, so re-planning, recovery and media
  adoption reproduce the planned bytes. The finalization companion intent and
  the checkpoint record move to format version 3; version 2 files are refused,
  so a state directory written by an earlier build needs a clean slate.
- Disclosed the REM-PARITY generation boundary: released generation-1 tapes
  and vectors are incompatible with the generation-2 terminal-index reader and
  writer on `main`.
- Corrected the specification publication state: concept DOIs are reserved and
  the first deposits remain pending; advanced the edited review copies to new
  draft identifiers.
- Replaced the vacuous published damage-matrix pass with an explicit,
  generation-checked compatibility rejection test.
- Documented REMP/REMR key-file bytes, transport trust boundaries, and recovery
  streaming semantics; added distinct `rem-recover` failure exit classes and
  `rem-daemon --version`.
- Expanded CI to include the chaos crate, all fuzz corpora, docs with warnings
  denied, MSRV verification, dependency auditing, and a static recovery binary.
- Corrected the declared MSRV from Rust 1.85 to the dependency floor of 1.88.
- Updated `h2` from 0.4.14 to 0.4.16 for RUSTSEC-2026-0258 and `anyhow`
  to 1.0.103 for RUSTSEC-2026-0190.
- Layer 5 wire presence for the terminal inventory, verification and
  finalization messages. 24 fields that some outcomes cannot know are now
  proto3 `optional`, and the daemon leaves them absent instead of sending 0 or
  an empty value: the `TapeInventory` selection, counts and digests;
  the `TapeIndexVerification` verified-prefix counts and digests;
  `TapeIndexSeparationHealth.verified_interior_record_count`; the
  `TapeFinalization` `operation_id`, `completed_replicas` and digests; and
  `TapeInventoryBotObject.stored_block_count`. A real zero, such as a tape with
  no Objects, a finalization before replica A or a two-record separation
  extent, is now sent as a present 0. The other 56 fields in these messages
  stay plain, each with its reason in `tools/wire-presence-ledger.txt`. Field
  numbers and types are unchanged.
- `rem tape inventory`, `rem tape verify-index` and `rem tape finalize` render
  an absent value as JSON `null`. In human output an absent count prints
  `unknown`, and an absent selection or operation id prints `-` as before. Five
  outputs that printed a fabricated `0` now print `null`: structural and
  Object counts for BOT-recovery-required, BOT classification counts on fast
  outcomes, `completed_replicas` for BUSY, `stored_block_count` for a torn BOT
  Object, and `verified_interior_record_count` for INVALID and UNKNOWN
  separations. The CLI accepts a finalization with no `operation_id` when an
  automatic trigger started it, requires both digests on every accepted
  finalization, and rejects a BUSY response that carries any of them. The CLI
  JSON schema identifiers stay at `v1` (and `rem.tape.finalization.v2`); the
  schemas already used `null` for absent values.
- Version skew: an older CLI or client reading a newer daemon is unaffected.
  A newer CLI reading an older daemon sees that daemon's real zeros as
  absent, because an older daemon cannot encode a present zero, and it
  refuses responses where presence is now required (for example an accepted
  finalization without both digests). Run the CLI and the daemon from the
  same build.
- The build no longer needs a system `protoc`. `remanence-api` compiles the
  Layer 5 protos in-process with protox (0.9.1). The generated Rust code is
  byte-identical to the `protoc` output. The descriptor set is identical
  except that protox's built-in well-known types carry no source info, which
  nothing reads. CI no longer installs `protoc`, and it sets `PROTOC` to a
  path that does not exist, so a regression fails the build.
  The README and quickstart now also state the one run-time requirement:
  `bsdtar`, for `rem archive build` and `rem archive extract` when a
  `.remwrap.tar` wrapper is involved.
- `rem archive build` and `rem archive extract` look for `bsdtar` only when a
  `.remwrap.tar` wrapper is involved. A build or scan looks once its plan holds
  a wrapper. A whole-object extract looks before it writes anything when the
  object holds one, so a host without `bsdtar` fails the command before the
  destination changes; it previously restored the files and then exited 1.
  Extract now unwraps only the object's own wrappers and leaves any other
  `.remwrap.tar` already under `--dest` as it is. `--no-unwrap`, range and
  blob-member extracts never need `bsdtar`.
- `tar_engine` is now `null` when no wrapper was involved, in the build
  report's `ingest`, the scan report, the `--manifest-out` manifest and the
  extract report's `unwrap`. A `--map` manifest's `tar_engine` is always
  `null`; it previously named a synthetic `source-map` engine. Under
  `--no-unwrap` the `unwrap` report now carries `tar_engine: null`. A wrapper
  index still always records its engine.
- Every `rem archive extract` JSON report gains `warnings`, an array of reader
  warning names. Whole-object and plaintext `--path`/`--range` extracts report
  `MissingManifest` for an object that reaches tar EOF without its manifest
  (REM-OBJECT §4.9). Encrypted range and blob-member extracts never read the
  manifest, and their array is always empty.
- The REM-ENCRYPT metadata decoder now rejects a negative integer anywhere in
  the value of an unknown key with `InvalidCborEncoding`, as §5.6 requires. It
  previously skipped one. The published vectors are unaffected.

## v0.1.0 — 2026-08-07

**Version renumbered downward: v1.0.0 → v0.1.0. No code changed.**

The July release was numbered 1.0.0. That was wrong. A 1.0 asserts that the
software has been exercised enough, on enough hardware, by enough people, to be
trusted with material that cannot be recovered if it is lost — and this
implementation has not. It has run on one virtual library family and one
physical library with one drive generation, and defects are still being found in
paths that a 1.0 should have shaken out. For software whose entire purpose is
holding the only remaining copy of something, that gap between the number and
the evidence is not a marketing question. It was corrected.

From here the software is **alpha**, and versioned in the 0.x line until the
operational record justifies otherwise.

Three things did **not** change:

- **The format specifications stay at 1.0.** REM-OBJECT Core Format 1.0,
  REM-PARITY 1.0 and REM-ENCRYPT 1.0 are versioned independently of this
  software — see [docs/versioning-explained.md](docs/versioning-explained.md).
  Their 1.0 rests on published text, a pinned test-vector archive, and an
  independent reader written from the specification alone that reproduces every
  vector. That claim is unaffected by the maturity of this implementation. The
  specifications remain review drafts until they freeze on 31 July 2027.
- **The v1.0.0 tag, release and Zenodo deposit remain published**, marked as
  superseded. They are cited by the specifications' provenance sections, and
  withdrawing a version claim in public is the honest way to correct it.
- **The code.** This release is the July tree plus documentation changes.

Note for anyone comparing versions mechanically: 0.1.0 sorts *below* the
withdrawn 1.0.0. That is intentional and is the cost of the correction. Nothing
was ever published to crates.io, so no dependency resolution is affected.

## v1.0.0 — 2026-07-25 (withdrawn; superseded by v0.1.0)

> **Withdrawn 2026-08-07.** This release was renumbered to v0.1.0 because the
> version number overstated the implementation's maturity. The deposit and tag
> remain in place for citation. See the v0.1.0 entry above.

First release of the Remanence reference implementation, distributed with the
format documents as a **review draft** (they were marked "Draft for review";
their concept DOIs were later reserved, but their first separate deposits are
still pending — see each document's Status section). Archived:
concept DOI
[10.5281/zenodo.21551570](https://doi.org/10.5281/zenodo.21551570), version DOI
[10.5281/zenodo.21551571](https://doi.org/10.5281/zenodo.21551571).

- **REM-OBJECT Core Format 1.0** — the durable archival object: a deterministic
  pax tar stream with per-file SHA-256 fixity, a CBOR manifest, and closed-form
  byte-range addressing, so any file or byte range is located by arithmetic with
  no scan, no index, and no decompression.
- **REM-PARITY 1.0** — the on-tape layout: one object per tape file,
  Reed–Solomon parity written in separate sidecar tape files, and repeating
  bootstrap blocks for catalog-free recovery of a bare or damaged cartridge.
- **REM-ENCRYPT 1.0** — an optional, per-object encryption profile: HPKE over the
  X-Wing hybrid KEM (X25519 + ML-KEM-768, per `draft-connolly-cfrg-xwing-kem-10`),
  with the chunk grid preserved so partial restore runs directly on ciphertext.
- **Verification** — a pinned test-vector archive accompanies the specifications;
  an independent Python reader written from the specification text alone
  reproduces every vector, including malformed inputs and their required errors.
  The archive current at this release was
  `b9be8760…`; the archive pinned by the specifications' first published
  revision is
  `77be73e780e9ff2c265c8357b6ba684b4c69800213820ae1331850f742b1d83d`, which
  adds the REM-OBJECT object-row vectors and the independent re-derivation
  tool without altering any pre-existing member.
- **Licensing** — the Rust reference implementation is Apache-2.0, the
  specification prose CC-BY-4.0, and the conformance vectors CC0-1.0.
