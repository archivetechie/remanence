# Configuration reference

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-daemon/src/entry.rs @ 4dc2a3c6 -->
## The config file

Remanence reads a single TOML file. `rem-daemon` and library-oriented
config-consuming commands take `--config <PATH>`, whose default is
`/etc/rem/config.toml`; no environment variable overrides that daemon path.
Standalone `rem` commands first honor an explicit `--config`. Without one,
they use `/etc/rem/config.toml` if it exists. If it does not, they create a
home-mode config at `${XDG_STATE_HOME:-$HOME/.local/state}/rem/config.toml`
with state beside it and a `default` tape pool. Every table rejects unknown
keys, so a typo is a hard error rather than a silently ignored setting.

Five sections are required: `[daemon]`, `[journal]`, `[audit]`, `[index]`
and `[cache]`. Everything else may be omitted and takes the defaults listed
below. All path values must be absolute.

A minimal working config:

```toml
[daemon]
state_dir = "/var/lib/rem"
default_idle_timeout_seconds = 300
drive_idle_unload_seconds = 300

[journal]
dir = "/var/lib/rem/journal"

[audit]
dir = "/var/lib/rem/audit"

[index]
sqlite_path = "/var/lib/rem/rem-state.sqlite"

[cache]
tape_catalog_dir = "/var/lib/rem/tape-catalog"
```

Note that the CLI's default gRPC endpoint is `unix:/var/lib/rem/rem.sock`,
which only lines up with the daemon if `state_dir` is `/var/lib/rem` (the
socket defaults to `<state_dir>/rem.sock`). If you put state elsewhere, pass
`--endpoint` to the CLI or set `socket_path` explicitly.

### Byte sizes

Keys documented as accepting byte sizes take either a bare integer or a
string with a suffix: `B`, `KiB`/`K`/`KB`, `MiB`/`M`/`MB`, `GiB`/`G`/`GB`,
`TiB`/`T`/`TB`, `PiB`/`P`/`PB`. Every suffix is a power of 1024 — `KB` means
1024 bytes here, not 1000.

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-daemon/src/entry.rs crates/remanence-daemon/src/tls.rs crates/remanence-api/src/mount.rs crates/remanence-library/src/handle/tape_io/media_gate.rs crates/remanence-api/src/write_owner/write_session.rs crates/remanence-api/src/write_owner/read_session.rs crates/remanence-api/src/write_session_ingress.rs crates/remanence-api/src/api_state.rs crates/remanence-api/src/engine/drive_adapter.rs crates/remanence-state/src/lock.rs crates/remanence-state/src/authority_manifest.rs @ b00887a25e94ec016ace10ac726a3296346b0454 -->
## `[daemon]` (required)

| Key | Type | Default | Remarks |
|---|---|---|---|
| `state_dir` | absolute path | required | Root directory for mutable daemon state, including the default socket, default spool, and `state.lock`. Every daemon holds that lock for its lifetime; offline state-mutating commands acquire the same lock (see [What ends up on disk](#what-ends-up-on-disk)). The path and its ancestors must contain no symlinks; mount or bind-mount the volume instead. |
| `default_idle_timeout_seconds` | integer > 0 | required | Write-session idle-close interval after an automatic checkpoint triggered by `checkpoint_max_age_seconds`. The session closes if no append follows before it expires. Session open and client-, size- or count-triggered checkpoints start no idle timer. Read sessions have no idle timeout; append-stream stalls use `append_ingress_idle_secs`. |
| `append_ingress_idle_secs` | integer > 0 | `300` | Bounds client inactivity during append ingress, including before Start. Counts only time waiting with no bytes received from the client; empty chunks do not reset it, and daemon backpressure does not count. |
| `shutdown_close_deadline_secs` | integer > 0 | `300` | Shared graceful shutdown deadline for every write session's final barrier, commit, and ending. At expiry no new drive command is issued; an issued command settles before the session records the tail it actually dispatched and leaves closeout due. |
| `closeout_alarm_after_secs` | integer > 0 | `259200` | Warn and audit `CloseoutOverdue` once per debt age per daemon run. Age is measured from the original uncovered commit, including when the tape is unavailable; this notification does not fence the tape. |
| `drive_idle_unload_seconds` | integer ≥ 0 | `300` | Rewind, unload, and return a seated cartridge to its home slot after this many idle seconds. `0` keeps it seated until eviction or explicit unload. Graceful shutdown leaves cartridges seated; startup registers them for the normal idle timeout. |
| `changer_not_ready_wait_seconds` | integer 0–3600 | `600` | Longest wait, measured from the start of the wait, for a changer MOVE MEDIUM that failed because the library was transiently not ready (`02/3B/12` medium magazine removed, `02/04/01` becoming ready, `02/04/18` door open). The daemon polls the changer, re-reads the source and destination, and retries the move up to three times only when both are unchanged; one deadline covers every retry. Shutdown cuts ordinary move waits; a MOVE following an issued UNLOAD still waits up to this bound. `0` fails such a move at once; a value above 3600 is refused at config load. See [Waiting for the library](guide-troubleshooting.md#waiting-for-the-library-open-magazine-or-door). |
| `spool_dir` | absolute path | `<state_dir>/spool` | Pre-commit append spool. Created with mode `0700` at startup. The kind of its filesystem decides how it is limited. On tmpfs or ramfs, one object received through the spool is at most 64 GiB and at most the effective `spool_tmpfs_ram_budget`, and every chunk received through the spool is counted against `io_memory_ceiling`. On any other filesystem (a disk), no I/O memory is reserved for the spool, and an object received through the spool is admitted when its declared size plus `spool_disk_reserve` fits in the filesystem's free space, less the bytes of other appends admitted and still arriving. There an object that declares its size has no fixed cap; a stream that declares no size keeps the 64 GiB cap and is admitted when the reserve alone fits. The disk rule applies on Linux, where the daemon reads the filesystem's kind. A canonical local start links an existing file into the spool and takes neither receive memory nor disk admission allowance. |
| `spool_tmpfs_ram_budget` | byte size > 0 | unset | Required acknowledgement when the spool resolves to tmpfs/ramfs. Spool growth reserves this fixed budget from the shared `io_memory_ceiling`; runtime `MemAvailable` never clamps or authorizes growth. Must be ≤ `io_memory_ceiling`. |
| `spool_disk_reserve` | byte size ≥ 0 | `"1GiB"` | For a spool on a disk (see `spool_dir`): the room required in the spool's filesystem beyond an object's declared size before the object is admitted. It is checked at admission and at no other time: a stream that declares no size reserves nothing and can write into it, and so can any other writer on the filesystem. Not used for a spool on tmpfs or ramfs. |
| `local_source_roots` | array of absolute paths | `[]` (local start refused) | Existing directories made before the daemon starts. At a writable start, each must be on the same mount as `spool_dir` in the daemon's mount namespace: a bind mount of the same filesystem is another mount. No root may equal, contain or lie inside the spool or another root, by configured or resolved path or directory identity. Startup walks held directory handles to detect aliases and containment; a future spool uses its deepest existing parent only to check whether a root contains it. The daemon checks and holds the roots before changing its filesystem; an empty list performs no root or spool check. Non-empty lists require Linux. A new directory at a configured root name is taken up only at the next start; until then, while that name names another directory or none, appends beneath it are refused with `local source root <root> was replaced after the daemon started; restart the daemon`, and they work again if the original directory returns to that name. Enabling a root lets any client with the write role name any regular file beneath it that the daemon can link; configuration and the daemon's own user are trusted. Within this boundary, distinct refusal texts can reveal existence, type and actual size beneath a root. On Linux with `fs.protected_hardlinks` enabled, a process may link a file it does not own only with `CAP_FOWNER`, or when it can both read and write a regular file without the set-user-ID bit and without the combination of set-group-ID and group execute. A link refusal carries the kernel's error. |
| `io_memory_ceiling` | byte size > 0 | `"24GiB"` | Fixed total for ALL pipeline I/O memory: tmpfs append-spool and overlap-ring reservations plus every drive's read reservoir, granted through one atomic permit manager. A fresh canonical parity append, including a local start, uses a fixed ring of 16 one-block buffers reserved from `io_memory_ceiling` as 16 × (block size + page size − 1) bytes, regardless of `staging_ring_buffers`, and a one-block batch by design. See the deployment note below. |
| `append_staging_mode` | `"serial"` \| `"overlap"` | `"overlap"` | `"serial"` spools an entire object to disk before any of it reaches tape (the write path described below). `"overlap"` admits an append into a shared ring buffer before the whole object has landed. An individual append is eligible only when the caller attests `source_replay_capability = REPLAY_FROM_START` (it can replay its source from byte zero after an interrupted overlap append) and supplies a nonempty caller object ID, declared size at least `append_overlap_min_bytes`, and binding start digest. Smaller objects use the spool with reason `below_overlap_min` and retain checkpoint batching. An unavailable ring reservation refuses the append with `RESOURCE_EXHAUSTED` before payload receive. Missing proofs use the completed spool; canonical starts also use the spool. Manifest-carrying logical starts remain unsupported and are refused. |
| `append_ring_bytes` | byte size > 0, ≤ `io_memory_ceiling` in overlap mode | `"8GiB"` | Maximum capacity of one overlap ring. Each object reserves the smaller of this capacity and its declared size rounded up to a 1 MiB slab. |
| `append_overlap_min_bytes` | byte size ≥ 1 MiB | configured `append_ring_bytes` | Minimum declared object size for the ring. Any value at least one slab is valid, including values above the ring capacity or memory ceiling. Below the ring size, qualifying objects can fit entirely in prefill; above it, objects between the ring size and this threshold still spool. This setting selects staging and never refuses an object on size. |
| `append_ring_high_pct` | integer 1..=100 | `90` | Ring occupancy percentage that starts or resumes tape submission. |
| `append_ring_low_pct` | integer 1..=99 | `25` | Ring occupancy percentage that pauses tape submission. |
| `checkpoint_max_bytes` | byte size > 0 | `"32GiB"` | Request the single checkpoint barrier when pending logical bytes reach this limit. |
| `checkpoint_max_objects` | integer > 0 | `200` | Request the single checkpoint barrier when the pending object count reaches this limit. |
| `checkpoint_max_age_seconds` | integer > 0 | `300` | Server-owned age deadline for an open batch. The timer queues its barrier through the drive actor, so an in-flight object finishes first. |
| `read_only` | bool | `false` | Reject state-changing API operations; skips library discovery and the drive pool at startup. Read-only and writable daemons both hold exclusive ownership of `state_dir` while running. |
| `socket_path` | absolute path | `<state_dir>/rem.sock` | Unix-domain gRPC socket. Parent directory created `0700`; socket chmod `0660`; connecting peers must be root or the daemon's own user. |
| `listen` | `host:port` string | unset | TCP listen address for mTLS gRPC. Requires `[daemon.tls]`. |

Checkpoint-batched durability is the only write mode, so there is no
`checkpoint_mode` key. A configuration that contains the key is rejected.

The service manager's stop timeout must cover the
[shutdown bound](guide-troubleshooting.md#a-drive-stays-not-ready-after-a-daemon-crash),
which is larger than `shutdown_close_deadline_secs` alone. If the service manager
kills the daemon before settlement, the next open uses crash recovery; complete
uncommitted objects require `rem tape supersede-tail`. Graceful shutdown leaves
cartridges seated. A dismount waiting for a closeout in progress stops before
issuing UNLOAD. Once UNLOAD has been issued, shutdown waits for the MOVE home;
the shutdown guidance includes that work in the bound. A failed MOVE or forced
kill can still leave a cartridge unthreaded. Startup proves a seated cartridge's
identity and append cursor at first use.

### Transport trust boundaries

The Unix socket and the optional TCP listener have deliberately different
authorization boundaries:

- The Unix socket accepts only a peer whose kernel-reported uid is root or the
  daemon's own uid. Once admitted, that local caller is trusted, receives the
  `System` role when it sends no role header, and self-identifies the audit
  actor through `x-remanence-actor`. Deployments must therefore protect both
  the `0700` socket directory and access to the daemon account.
- The TCP listener requires a client certificate signed by the configured CA.
  Its explicit `remanence-role` subject attribute selects the role; otherwise
  access defaults to read-only. Certificate revocation is not implemented, so
  removing a client requires rotating the trusted CA or issuing a
  replacement trust bundle and restarting the daemon.

Authenticated API clients can receive internal-error text that may
include host paths or SQLite diagnostics. Treat both transports as
administrative interfaces rather than exposing them to untrusted tenants.

### I/O memory ceiling deployment note

Run the daemon under a cgroup memory limit (systemd `MemoryMax`). Set
`MemoryMax` to at least `io_memory_ceiling` plus the daemon's own baseline
memory; leaving 2 GiB or more above the ceiling is a reasonable margin. Set
systemd `LimitMEMLOCK` to at least the ceiling. This is a safe upper bound,
because only read-reservoir slabs are locked into memory.

Successfully locked read-reservoir slabs stay in RAM. Minimum slabs that
fall back to unlocked memory can be swapped out. A tmpfs spool is counted
against the ceiling but is not guaranteed to stay in RAM: tmpfs pages are
file-backed and can be swapped under memory pressure. The reservation
bounds the spool's size, not its residency.

At startup the daemon reads `MemAvailable` and `RLIMIT_MEMLOCK` once and logs
a warning if either looks too small. The ceiling is the limit the daemon
enforces, and the cgroup limit is the backstop if the daemon's accounting is
wrong.

### `[daemon.tls]`

Optional, but must be present if and only if `listen` is set. All three keys
are required, with no defaults:

| Key | Meaning |
|---|---|
| `cert` | Server certificate PEM. |
| `key` | Server private key PEM. The file must not be group- or world-accessible (mode bits `077` must be clear) or the daemon refuses to start. |
| `client_ca` | CA certificate PEM that every client certificate must chain to. Clients without a valid certificate are rejected at the TLS layer. |

### gRPC transport flow control

The daemon explicitly advertises 4 MiB HTTP/2 initial stream and connection
flow-control windows on both its Unix-socket and TCP/mTLS servers. These values
are compiled transport defaults rather than configuration keys. The restore
server defaults a client-requested `stream_chunk_bytes = 0` to 256 KiB and
bounds its delivery queue to a 4 MiB byte budget (or one message when a client
explicitly requests a chunk larger than that budget).

TCP clients must configure matching HTTP/2 initial stream and connection
windows of at least 4 MiB; changing only the server cannot remove a smaller
client receive window. With tonic, apply `initial_stream_window_size(4 * 1024 *
1024)` and `initial_connection_window_size(4 * 1024 * 1024)` to the client
`Endpoint`. The `rem` CLI has no flag for these values, so a client implementation sets
them directly.

### HTTP/2 keepalive (dead-peer detection)

Like the windows, these are compiled transport defaults, not configuration
keys:

- **Server (tonic builder, both listeners — TCP/mTLS and Unix socket):**
  `http2_keepalive_interval = 30 s`, `http2_keepalive_timeout = 20 s`.
- **Client (tonic `Endpoint`):** `http2_keep_alive_interval = 30 s`,
  `keep_alive_timeout = 20 s`, `keep_alive_while_idle(true)`.

The keepalive PING runs while streams are idle or stalled on the sender. A
read session whose reservoir is parked behind a stalled sender is in exactly
that state. A half-open peer (one that lost power and never sent a FIN) is
detected within the interval plus the timeout, about 50 s at most, and the
daemon then closes the connection, stream, receiver, and session. The drive
parked for that session does not move.
This bound allows the daemon to keep a drive parked indefinitely for a client
that is slow but alive. An integration test covers the half-open case while
the drive is parked.

<!-- code-anchor: crates/remanence-state/src/config.rs @ 244bc6de -->
## `[[libraries]]`

An array-shaped allowlist of tape libraries. Libraries not listed here remain
visible to discovery but are never mutated. Serials must be non-empty and
unique. The daemon opens every configured library and owns a changer actor plus
one actor for each of its drives. Drive bays are addressed by the pair
`(library serial, element address)`, so two libraries may safely use the same
bay numbers. Tape UUID ownership remains global across the daemon: the same
tape cannot be opened concurrently through different libraries.

Libraries not listed here may coexist on the host and remain visible in
discovery, but requests that could move media reject them as non-operated.
For a request naming a tape UUID, Remanence finds its catalogued barcode in the
current inventory and requires exactly one matching configured library. An
absent cartridge is reported as not found; the same barcode appearing in two
operated libraries is an ambiguity and fails closed before robotics.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `serial` | string | required | Library serial (VPD page 0x80 of the medium changer; `rem libraries` shows it). |
| `allow_derived_drive_identity` | bool | `false` | Permit operating drive bays whose identity had to be derived rather than read directly from the device. |

```toml
[[libraries]]
serial = "DEC91001xx"

[[libraries]]
serial = "DEC91002xx"
```

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-cli/src/standalone.rs @ 4dc2a3c6 -->
## `[home]`

`rem setup` saves a default drive here in the generated home config:

```toml
[home]
drive_serial = "HU1234ABC5"
```

`drive_serial` is an optional VPD page 0x80 serial. Each invocation discovers
its current path and requires exactly one match. This saved serial authorizes
the implicit device only; an explicit `--device` still needs `--allow-device`.
A `[[standalone_drives]]` entry asserts ownership and is separate from this
selection.

An explicit device routes to standalone. Standalone-only verbs also route
directly. Shared verbs such as put, get, init and finalize use the saved home
drive only with no explicit `--config` or `--endpoint` and no
`/etc/rem/config.toml`. Otherwise they use the library/daemon route. Help uses
the same rule. See the [CLI routing table](reference-cli.md#standalone-drives).

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-cli/src/standalone.rs @ 4dc2a3c6 -->
## `[[standalone_drives]]`

An optional list of drive serials the operator asserts are standalone. Normal
complete discovery proves this automatically when no changer claims a drive.
The pin is for hosts where a tape/changer probe fails and discovery cannot
prove non-ownership. Non-tape sysfs types are skipped without making discovery
incomplete.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `serial` | string | required | The drive's VPD page 0x80 serial, as printed by `rem drives --json`. |

```toml
[[standalone_drives]]
serial = "HU1234ABC5"
```

This entry never maps the drive to a library bay and does not override a
positive or unresolved changer claim. Standalone writes still refuse when a
visible library has an unresolved drive bay. Authorization is still required:
either the saved `[home] drive_serial` for
an implicit device or `--allow-device <SERIAL>` for an explicit one.

<!-- code-anchor: crates/remanence-state/src/config.rs @ 244bc6de -->
## `[[tape_pools]]` and `[[tape_pool_rules]]`

Tape pools group cartridges for write targeting; a write session names a
pool, and Remanence picks the tape. Pool ids may use letters, digits, and
`._:-`, and must be unique.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `id` | string | required | Stable pool identifier. |
| `scheme` | parity name | unset | Parity geometry for a newly initialized standalone cartridge. Home-mode generated pools use `"custom:128,4,1"`; `"default"` selects the block-size-aware library geometry. When unset, initialization uses that library geometry. |
| `display_name` | string | unset | Human-readable label. |
| `copy_class` | string | unset | Copy-segregation axis (for example `copy-a`), so redundant copies land on different pools. |
| `content_class` | string | unset | Content-segregation axis (for example `camera`). |
| `selection_policy` | string | `"complete-or-fill"` | Within-pool tape choice: `"complete-or-fill"` or `"fill-oldest"`. |
| `watermark_low` | float | `0.92` | Fill target as a fraction of capacity; a tape at or above it is a candidate for sealing. |
| `watermark_high` | float | `0.97` | Usable-capacity cap below end-of-media. Must satisfy `0 < low < high <= 1`. |
| `capacity_cap` | byte size | unset | Optional conservative capacity basis `C` for this pool. Must be nonzero and strictly below the detected raw capacity of every selected cartridge; equality and upward caps are rejected. |
| `block_size` | byte size | `262144` (256 KiB) | Fixed tape block size applied when a fresh tape is initialized into this pool. Must be exactly 256 KiB, 512 KiB, or 1 MiB. |
| `min_object_size` | byte size | `0` | Minimum object/bundle size the orchestrator promises; checked against the watermark band. |

### Within-pool tape choice

The configured policy ranks eligible tapes, including tapes held for short
session endings or worker closeout. A pool open waits when the selected tape is
held, then checks admission again. Closeout-due tapes are preferred when they
fit, including the pending sidecar charge; there is no recency override.
Debt parked for operator intervention ranks after every other eligible tape.
It remains eligible when no alternative fits, so admission reports the actual
refusal. If that refusal has also marked the tape `recovery_required`, the
original parked refusal is reported when no writable alternative remains.
Live sessions and finalization remain excluded. These holds count as reserved
before fullness and fence checks, so even a full or fenced held tape can produce
`NoUnreservedWritableTapes`. A closing tape without durable authority also counts
as reserved.

Capacity admission subtracts the exact terminal reserve before admitting an
Object. The terminal reserve is the space the tape must keep free for the
terminal suffix (three index copies, A, B and C, with two separation extents
between them; see the [glossary](reference-glossary.md#formats-and-objects)).
For block size `B`, the number of structural rows `S` that precede replica A
(one per tape file before the terminal suffix), the number of Object rows `R`
(one per Object), and the number of records `G` in each separation extent, the
reserve is
three replicas of `2 + ceil((64S + 256R)/B)` records plus two `G`-record separation
extents, five filemarks, pending parity closeout (including a final ParityMap when the
sidecar directory is nonempty), and the implementation's safety
allowance. The watermarks do not authorize consuming this reserve; increasing
`block_size` changes replica rounding and the default 1 GiB separation-extent
record count.

Ordinary production recovery on positively identified rewritable media uses
checkpoint EOD and a whole-Object source replay. Ordinary Object sessions
reject WORM media and an unknown WORM state, because an in-place rewrite of the
tail is impossible on WORM media.

`[[tape_pool_rules]]` maps barcodes to pools by prefix. Prefixes are ASCII
alphanumeric, matched case-insensitively, longest match wins, and each
`pool_id` must reference a defined pool:

```toml
[[tape_pools]]
id = "archive-a"
display_name = "Archive copy A"

[[tape_pool_rules]]
prefix = "RMA"
pool_id = "archive-a"
```

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-api/src/lib.rs crates/remanence-api/src/drive_collection.rs @ b00887a25e94ec016ace10ac726a3296346b0454 -->
## `[verification]`

| Field | Type | Default | Meaning |
|---|---|---|---|
| `route` | `"walk"` or `"one_pass"` | `"walk"` | Full-verification route used by the daemon. |

The `one_pass` route validates the terminal replicas and separations, then
measures the prefix in file order. It reads through a file only when full
verification reads every block. Other files use filemark spacing. A file that
requires spacing contributes no streamed observations to protected-content
checks; those checks reread its blocks. Provisional results are accepted only
after the measured prefix agrees with every replica.

Any attempt error except cancellation discards the provisional results and runs
the walk route from the start. Cancellation propagates immediately. Device and
transport faults propagate when the walk encounters them.

The verification log event and operation progress record `route`,
`one_pass_fell_back`, and `fallback_reason`, including on verification errors.
Initial progress shows the configured route. On fallback, `route` becomes
`walk`. Replica rows with no parity sidecar select `walk` directly, with
`one_pass_fell_back=false` and `fallback_reason=no_parity`.

Forward prefix reads use the `one_pass_prefix` I/O phase. Index-first terminal
reads use `walk_terminal`; directory reads use `parity_map`. The standalone
`rem tape verify --full` command keeps the walk route.

## `[drives]`

Drive-stewardship settings. The whole section is optional.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `managed_libraries` | array of strings | `[]` | Library serials whose drives Remanence actively stewards (polling, cleaning, history). Empty means all configured daemon-operated libraries. |
| `foreign_counter_poll` | duration string | `"60m"` | Accepted, but foreign (unmanaged) drives are not polled in this version. |
| `foreign_tapealert` | bool | `false` | Accepted, but foreign drives are not polled for TapeAlert in this version. |
| `heartbeat` | duration string | `"1h"` | Liveness cadence for managed drives. |
| `snapshot_miss_alarm` | integer | `3` | Consecutive missed health snapshots before an alarm is raised. |

The daemon reports `ForeignDrivePollDisabled: foreign drive health polling is off`
and polls no foreign drive, regardless of these two settings.

## `[cleaning]`

Automatic drive cleaning. Optional.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `auto` | bool | `true` | Enable automatic cleaning runs. |
| `voltag_prefixes` | array of strings | `["CLN"]` | Barcode prefixes recognized as cleaning cartridges. |
| `use_warn` | integer | `45` | Cleaning-cartridge use count that triggers a warning. |
| `complete_timeout` | duration string | `"10m"` | Maximum duration of one cleaning run. |
| `min_cycle_duration` | duration string | `"60s"` | Shortest duration accepted as a genuine completed cleaning cycle. |
| `min_interval` | duration string | `"12h"` | Minimum interval between automatic cleans of the same drive. |
| `weekly_cap` | integer | `4` | Maximum automatic cleans per drive per week. |

## `[livestatus]`

Serves `rem top` and the live-status RPC. Optional.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `min_poll_interval` | duration string | `"250ms"` | Daemon-enforced minimum client poll interval. |
| `foreign_changer_poll` | duration string | `"60s"` | Inventory poll cadence for foreign changers while live-status clients are active. |
| `foreign_poll_lease` | duration string | `"5m"` | How recently a client must have polled to count as active. |

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-library/src/handle/mod.rs @ 1dd451b2 -->
## `[tape_io]`

Tape I/O batching and staging-ring settings. Optional. Fixed-block pipelined
submission is the only path for streaming restores and staged nonparity writes,
and a key for any other mode is rejected. Full verification uses its own strict
batch reader, which issues fixed-block commands of the same size but does
not use these settings.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `staging_ring_buffers` | integer 2..=16 | `4` | Page-aligned buffers allocated per active drive for staged submission. A fresh canonical parity append, including a local start, uses a fixed ring of 16 one-block buffers reserved from `io_memory_ceiling` as 16 × (block size + page size − 1) bytes, regardless of `staging_ring_buffers`, and a one-block batch by design. |
| `write_batch_blocks` | integer > 0 | `16` | Fixed-size records requested per WRITE(6) before the SG driver or HBA clamps the transfer. |
| `read_batch_blocks` | integer > 0 | `16` | Fixed-size records requested per READ(6). |
| `read_reservoir_bytes` | byte size > 0 | `"8GiB"` | Per-restore-stream reservoir target. Must hold at least `staging_ring_buffers × effective_read_batch_blocks × block_size` and must not exceed `io_memory_ceiling`. |
| `read_reservoir_high_pct` | integer 1..=100 | `90` | Stop issuing READs when reservoir occupancy reaches this percentage of its effective capacity. Must be greater than `read_reservoir_low_pct`. |
| `read_reservoir_low_pct` | integer 1..=99 | `25` | Resume READ submission after occupancy drains to this percentage. Must be less than `read_reservoir_high_pct`. |
| `position_check_bytes` | byte size | `1073741824` (1 GiB) | Cadence of mid-stream READ POSITION drift tripwires. `0` disables mid-stream checks (boundary checks remain). |
| `position_check_bytes_ranged` | byte size > 0 | `"256MiB"` | Proof cadence for hash-less ranged reads, effectively clamped to half the active reservoir. |

Two different points enforce these constraints. Config *loading* rejects
`high_pct ≤ low_pct` (or either out of `1..=100`/`1..=99`), a zero or
out-of-range `staging_ring_buffers`, and a `read_reservoir_bytes` that is
zero or exceeds `io_memory_ceiling` — these fail at daemon startup or CLI
config load, before anything touches hardware. A reservoir smaller than
the minimum staging pool (`staging_ring_buffers × read_batch_blocks ×
block_size`) is instead caught later, the first time a read pipeline
actually starts (`"read reservoir N bytes is smaller than minimum pool M
bytes"`) — a config that passes validation can still refuse the first
read if these two settings are mismatched.

Read reservoirs use `mlock` to keep tape data in RAM and avoid swap-related
page faults in the hot loop. Locking supports throughput; SG_IO correctness
does not depend on it. If `mlock` returns `ENOMEM`, `EPERM`, or `EAGAIN` for a
minimum slab, the read keeps that slab and its memory reservation unlocked.
Other lock errors refuse startup. Growth above the minimum stops on any lock
failure and continues with the existing buffers. The first fallback in each
process warns that tape data may be swapped and reports the soft
`RLIMIT_MEMLOCK` limit, slab size, and unlocked minimum count. Raise the limit
with `ulimit -l`, `LimitMEMLOCK=` for the daemon unit, or a `security/limits.d`
entry for the user. `rem doctor` reports a low limit as an advisory warning.
Read diagnostics include `minimum_slabs_locked` and `minimum_slabs_unlocked`.

### Sizing the lock limit

Only the read reservoir is locked into memory, so the soft `RLIMIT_MEMLOCK`
limit of the daemon, or of `rem` for a standalone restore, is sized from
reads. Streaming restores and staged nonparity writes transfer up to
`effective_batch_blocks × block_size` bytes per data command.
The requested count is
`read_batch_blocks` for reads and `write_batch_blocks` for staged nonparity
writes; the sg buffer capacity for the actual block size can limit these
batches, but the lock limit does not change them. For staged nonparity writes,
the write staging ring holds `staging_ring_buffers` write batches per active
drive in ordinary, unlocked memory. Ordinary plaintext and encrypted parity
appends write directly through `ParitySink`, using neither the configurable
staging ring nor the `write_batch_blocks` setting. A fresh canonical parity
append, including a local start, uses a fixed ring of 16 one-block buffers
reserved from `io_memory_ceiling` as 16 × (block size + page size − 1) bytes,
regardless of `staging_ring_buffers`, and a one-block batch by design. Each
restore stream's read reservoir starts with `staging_ring_buffers` slabs of
one read batch each, which is
the minimum `rem doctor` checks, and grows towards `read_reservoir_bytes`,
locking each slab it adds. Below the minimum, slabs fall back to unlocked
memory with the `read reservoir uses unlocked buffers` warning; above it,
growth stops at the limit with
`read reservoir growth stopped at effective cap`. For every reservoir to
reach its target, the limit must cover `read_reservoir_bytes` times the
number of concurrent restore streams. A limit equal to `io_memory_ceiling`,
or unlimited, always does, because the ceiling bounds all reservoirs
together.

| Case | Slab: batch × block size | Minimum: slab × ring buffers | Under an 8 MiB limit |
|---|---|---|---|
| Defaults: 16-block batch, 256 KiB blocks, 4 ring buffers | 16 × 256 KiB = 4 MiB | 4 MiB × 4 = 16 MiB | Two of the four minimum slabs stay unlocked, and the reservoir does not grow. |
| A 1 MiB sg grant clamps the batch to 4; otherwise defaults | 4 × 256 KiB = 1 MiB | 1 MiB × 4 = 4 MiB | The minimum is locked, and growth stops at 8 slabs (8 MiB) of the 8 GiB target. |

<!-- code-anchor: crates/remanence-state/src/config.rs crates/remanence-state/src/paths.rs crates/remanence-state/src/checkpoint.rs crates/remanence-api/src/lib.rs crates/remanence-state/src/authority_manifest.rs crates/remanence-state/src/library_log/store.rs crates/remanence-state/src/lock.rs @ b00887a25e94ec016ace10ac726a3296346b0454 -->
## `[journal]`, `[audit]`, `[index]`, `[cache]` (required)

These four sections place the durable state. They are deliberately
independent paths — nothing forces them under `state_dir`, though the
minimal config above puts them there.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `journal.dir` | absolute path | required | Directory containing `tapes/<lowercase-simple-uuid>.remtape`, one authority log per tape with or without parity. The authority marker binds this configured root to the state directory. |
| `journal.require_trusted_volume` | bool | `true` | Refuse to start if state, journal, audit, index, cache, or socket paths sit on tmpfs, ramfs, NFS, SMB/CIFS, or overlayfs. This controls filesystem types for these state paths only; the journal directory's own check always applies, regardless of this setting or `--allow-untrusted-state-volume`. The journal needs a local ext3, ext4, XFS, btrfs, ZFS, f2fs or bcachefs filesystem with write barriers on; Remanence checks the mount's options and ZFS flush switches. `rem doctor` reports `journal volume` and, on accepted ZFS volumes, the advisory `journal sync` property check. Remanence makes its records durable with fsync, as a database does; it cannot test whether a disk keeps what it confirms. **Torn-tail READ refusal.** A power cut during a tape write can leave a torn tail. If `rem put` prints a sentence beginning `If the drive lost power during a write,`, run the inspection command it names. Its diagnostic begins `append suffix at LBA` or `tape identity invalidated`. An initial `supersede-tail` inspection changes nothing on tape and exits 1; discarding this tail is not available in this release, including with `--confirm-supersede`. Earlier checks can refuse before inspection. A newer state directory does not repair this READ failure; another write that meets it refuses again. The tail refusal itself leaves earlier files available for recovery. Try `rem tape restore --scan --out rescued` on a standalone drive, with `--private-key` for encrypted files. Discovery precedes extraction and can stop on another error, such as `03/11/00` while measuring filemarks. Where read admission permits, try `rem get` for known committed files. An incomplete candidate makes extraction exit 1; exit 0 covers only the candidates discovered. Check the report and rescued files before [`rem tape retire`](reference-cli.md#rem-tape-retire), whose conditions still apply. To write elsewhere, use another eligible tape; the [standalone](reference-cli.md#rem-put-standalone) and [library](reference-cli.md#rem-put-library) reference sections give the drive, guard and endpoint options. **Lost journal records.** If a power cut loses the last journal records, nothing on tape is lost or overwritten. The next write to that tape can stop with `TailBeyondKnownState`. For journal-record loss, start from a newer state directory that accounts for the data, or try recovery as described above. After `TailBeyondKnownState`, discard is refused in this release if the tape log has a latest commit and no open write session. If this state records no prior commit for the tape, or still shows an open write session, you can preview the suffix and confirm discard if the recovery checks pass. Keep a tape whose suffix cannot be discarded closed for writing, or follow the retirement procedure; account for the whole suffix before confirming any discard. A UPS, or a disk with power-loss protection, removes this power-cut exposure. Never edit `queue/write_cache` or mount with `nobarrier`, `barrier=0`, f2fs `fsync_mode=nobarrier` or `checkpoint=disable` (including `checkpoint=disable:…`), or bcachefs `journal_flush_disabled`. On ZFS keep `zfs_nocacheflush` and `zil_nocacheflush` at `0` and the dataset's `sync=standard`. |
| `audit.dir` | absolute path | required | Directory holding the library log's `*.remlib` segments, `library-log.lock`, `library-log.ambiguous` and `library-log.fence-reconcile`. The segments record withdrawals, fences, barcodes and pools. The state directory's `authority-manifest.json` binds the log's root and identity. |
| `audit.fsync` | bool | `true` | Controls sync for legacy audit appends only. Every library-log record, `Diagnostic` included, syncs before returning regardless of this setting; segment rotation also syncs. |
| `audit.clock_forward_tolerance_seconds` | integer | `300` | Accepted and range-validated, but has no effect in this version; production does not read it. |
| `index.sqlite_path` | absolute path | required | The SQLite catalog projection file. The filename is yours to choose; `rem-state.sqlite` is the conventional name. This file is a rebuildable cache — see `rem rebuild-catalog-from-journals`. |
| `cache.tape_catalog_dir` | absolute path | required | Directory of per-tape catalog cache files. |

`state_dir`, `journal.dir` and `audit.dir` may have no symlink at any ancestor;
startup refuses with `authority path contains a symlink` or
`state lock path contains a symlink`. Mount or bind-mount the volume instead.

<!-- code-anchor: crates/remanence-daemon/src/entry.rs crates/remanence-chaos/src/lib.rs crates/remanence-state/src/audit.rs crates/remanence-state/src/state.rs crates/remanence-state/src/lock.rs crates/remanence-state/src/library_runtime.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/lib.rs @ 35fc920573f5b874c26c0dd9e2c443d43451bca5 -->
## Environment variables

Remanence reads very little from the environment; configuration belongs in
the config file.

| Variable | Read by | Meaning |
|---|---|---|
| `RUST_LOG` | `rem-daemon` | Standard tracing filter (via tracing-subscriber's env filter). Defaults to `info` when unset or unparsable. |
| `XDG_STATE_HOME` / `HOME` | standalone `rem` home mode | State root when no explicit config and no `/etc/rem/config.toml` exist: `$XDG_STATE_HOME/rem`, otherwise `$HOME/.local/state/rem`. Paths must resolve to an absolute location. |
| `REM_CHAOS_ENABLED` | chaos-aware binaries | First gate for fault injection. Truthy values: `1`, `true`, `TRUE`, `yes`, `YES`, `on`, `ON`. |
| `REM_CHAOS_ALLOW_REAL` | `rem-debug` | Second gate, required in addition to `REM_CHAOS_ENABLED` before real hardware transports are wrapped with fault injection. Both unset is the safe production state. |
| `REM_CHAOS_STATE` | chaos engine | Path to the chaos scenario state file; required when chaos is enabled. |
| `USER` / `LOGNAME` | library-log actor | Recorded as the acting user for local CLI mutations; falls back to a system actor. |
| `HOSTNAME` | lock file | Last-resort host identity after `/etc/machine-id` and `/proc/sys/kernel/hostname`. |

Hardware integration tests read additional `REM_QUADSTOR_*` variables; they
are documented in the test modules and are never read by production code.

The coordinated harness has two separately gated fault surfaces. TIX retains
`REM_TIX_TERMINAL_FAULT_ENABLE` and `REM_TIX_TERMINAL_FAULT_PLAN`; its enable
value is `terminal-index-tape-log-v2-abort`, and its plan and evidence schemas
are `rem.tix.terminal-fault-plan.v2` and `rem.tix.terminal-fault-evidence.v2`.
Its fsync cuts are `before_tape_log_fsync` and `after_tape_log_fsync`.
WOR retains `REM_WOR_DIRECT_REPLAY_FAULT_ENABLE` and
`REM_WOR_DIRECT_REPLAY_FAULT_PLAN`; its enable value is
`direct-replay-after-tape-log-v2-abort`, and its plan and evidence schemas are
`rem.wor.direct-replay-fault-plan.v2` and `rem.wor.direct-replay-fault-evidence.v2`.
Its hook is `abort_after_tape_log_append`. Both surfaces report
`tape_log_sequence` and `tape_incarnation`; old split-journal fsync aliases and
v1 plans are rejected.

<!-- code-anchor: crates/remanence-state/src/paths.rs crates/remanence-state/src/lock.rs crates/remanence-daemon/src/lib.rs crates/remanence-state/src/calibration.rs crates/remanence-state/src/library_runtime.rs crates/remanence-state/src/authority_manifest.rs crates/remanence-state/src/state.rs crates/remanence-state/src/projector/tape_log_projection.rs crates/remanence-state/src/state/authority_reset.rs crates/remanence-state/src/authority_layout.rs crates/remanence-cli/src/standalone.rs @ b00887a25e94ec016ace10ac726a3296346b0454 -->
## What ends up on disk

For the minimal config above, a running daemon owns:

```text
/var/lib/rem/                     state_dir
/var/lib/rem/state.lock           daemon/offline-state kernel ownership lock (see below)
/var/lib/rem/rem.sock             gRPC Unix socket (mode 0660)
/var/lib/rem/spool/               pre-commit append spool (mode 0700, spool-<uuid>.bin files)
/var/lib/rem/authority-format     layout marker bound to the canonical journal root
/var/lib/rem/authority-manifest.json
                                 canonical tape/library root bindings and library UUID
/var/lib/rem/journal/tapes/*.remtape
                                 per-tape authority logs
/var/lib/rem/journal/tapes/*.lock  stable per-tape leases
/var/lib/rem/journal/tapes/*.ambiguous
                                 uncertain-authority fences
/var/lib/rem/authority-reset-receipt.json
                                 active declared-reset receipt
/var/lib/rem/reset-archives/reset-<number>/
                                 prior catalog.sqlite (and -wal/-shm when present),
                                 authority-format, authority-manifest.json,
                                 config.snapshot, audit/, journals/ and
                                 previous-reset-receipt.json when present
/var/lib/rem/audit/*.remlib        typed library authority segments, ordered by first sequence
/var/lib/rem/audit/library-log.lock
                                 stable library authority lease
/var/lib/rem/audit/library-log.ambiguous
                                 uncertain library authority; blocks startup
/var/lib/rem/audit/library-log.fence-reconcile
                                 tape UUIDs whose owed fences need reconciliation
/var/lib/rem/rem-state.sqlite     rebuildable SQLite catalog projection
/var/lib/rem/tape-catalog/        per-tape catalog cache files
/var/lib/rem/calibration/control.remcalibration
                                 durable calibration-control store: per-volume write
                                 epoch and read-order calibration state (see
                                 architecture-overview.md#read-order-planning);
                                 independent of the SQLite projection, never
                                 rebuilt or reset
```

An ambiguity marker in either log family prevents startup and survives a restart.
After stopping the daemon and fixing the storage problem, use
`rem-debug library-log inspect --config <PATH>`, followed by
`rem-debug library-log recover --config <PATH> --confirm-clear-ambiguity`.
Recovery clears tape markers before the library marker. It writes a synced
recovery diagnostic if it clears any marker or finds
`library-log.fence-reconcile`.

Home mode uses a different generated layout under
`${XDG_STATE_HOME:-$HOME/.local/state}/rem/`:

```text
config.toml                     generated config, default pool, saved home serial
state.lock                      invocation ownership lock
authority-format                layout marker
authority-manifest.json         canonical tape/library root bindings and library UUID
journals/tapes/                 per-tape logs, leases and fences
index/rem-state.sqlite          rebuildable catalog
cache/tapes/                    tape catalog cache
audit/                          *.remlib segments, library-log.lock,
                                library-log.ambiguous and library-log.fence-reconcile
calibration/control.remcalibration
                                durable calibration state
```

No socket or running daemon is required for direct standalone operations.

The library log (`audit.dir`) and the tape logs (`journal.dir`) are the records
that cannot be rebuilt. Both grow only at the end. Copy them to another machine
often, a minute or two apart on a working archive, and keep dated generations.
Keep the state directory's `authority-format` and `authority-manifest.json`
with them, together with the configuration. The catalog is rebuilt from the two
logs. The tape-log, library-log, catalog and state-directory paths are configured
independently, so check that a backup of "the state directory" includes each.

Restore the whole state together from a matching backup: both logs, the
catalog, both authority files and the configuration, at their configured paths.
Moving the catalog aside before a rebuild removes the only witness that the
library log may be older than the catalog. An older copy knows nothing
decided after it: a tape withdrawn or fenced since then is not withdrawn or
fenced in the restored state, and a tape first provisioned since then is unknown
to it. Before starting the service on restored state, list the tapes used,
withdrawn or fenced since the copy's date.

In a library, each tape the restored state knows and a pool has written
since the copy is checked on the pool's first write to it under the restored
state, and data there that the restored state does not account for can
refuse that write. If admission reports `TailBeyondKnownState`, the tape
is closed for writing, and a pool request can try another eligible tape.
The `append_admission_refused` fence itself permits read sessions, but
contradicted tape admission or another blocking fence prevents
them. A contradiction with the tape's recorded ending also blocks read
sessions. Before starting the service on restored state, each pool should
have a writable tape that the restored state knows and that the pool has not
written since the copy. The restored catalog does not list a tape's data
written since the copy. Do not discard that data unless its objects are
known to be unneeded.
If admission reports `TailBeyondKnownState` and the restored tape log has a
latest commit but no open write session, that data cannot be discarded in this
release: keep the tape closed for writing, withdraw it with `rem tape retire`, or start from a newer copy of the state directory.

On a parity pool, if the restored tape log still owes closeout, retirement
refuses with `CloseoutRequired`. Closeout stays refused under either
`append_admission_refused` or `session_suffix_contradiction`.
For that tape, use `rem tape supersede-tail` only where discard applies, or
start from a newer copy of the state directory.

Keep the recorded paths on a replacement server. If the state-directory,
`journal.dir` tape root or `audit.dir` root differs from `authority-manifest.json`,
daemon startup, rebuild and direct state opens refuse with
`authority manifest format or configured root binding differs; declared reset required`.
Commands using the runtime configuration loader can instead report
`This state directory predates the current tape-log format.` when the journal
root differs from `authority-format`. Both messages mention reset, but reset
also refuses this path mismatch and erases nothing. Restore the recorded paths
or point the configuration at them. Without the authority files, populated logs
are refused; see [authority-layout refusals](guide-troubleshooting.md#authority-layout-refusals-and-declared-reset).
With an older backup, an unrecorded complete object on the tape can refuse
the write with `TailBeyondKnownState`. Restore newer state to keep the
data; outside a library, catalogless `tape restore --scan` can rescue files.

Standalone commands that open state acquire the state lock for one invocation
and release it when they exit. Tape decisions are recorded in the library log;
committed tape content and finalization progress are recorded in the tape logs.
Display-only commands such as `rem list`, `setup`, `doctor`, `drives` and
`diagnostics` do not open a state owner. A command that opens a drive also holds a
per-drive lock file, `/run/lock/rem/<drive serial>.lock`, for the invocation.
That file lives outside the state directory, so `/run/lock/rem` must exist and
be writable by the user who runs `rem`; the
[standalone guide](guide-standalone-drive.md#what-you-need) creates it for the
`tape` group and recreates it at boot.

The per-tape log is the authority while a tape is open and during terminal
repair, with or without parity. In addition to the open prefix, it records
the immutable terminal plan and the last
barrier-proved progress state: `BeforeReplicaA`, `AfterReplicaA`,
`AfterSeparationAb`, `AfterReplicaB`, `AfterSeparationBc`, or
`AfterReplicaC`. Once finalization begins,
Object admission is permanently disabled. A failure enters
`RecoveryRequired`; only missing terminal suffix components may be written at
their proved positions, never a new Object or a second terminal suffix. SQLite
and the per-tape catalog files remain rebuildable projections.

<!-- code-anchor: crates/remanence-state/src/projector/index.rs crates/remanence-state/src/authority_layout.rs crates/remanence-state/src/state.rs crates/remanence-state/src/state/authority_reset.rs crates/remanence-state/src/authority_manifest.rs crates/remanence-cli/src/standalone.rs @ b00887a25e94ec016ace10ac726a3296346b0454 -->
The marker contains `remanence-tape-log-v3\n`, the canonical configured journal
root encoded as a JSON string, and a final `\n`. SQLite uses schema 26. In a
current authority directory, daemon startup, catalog rebuild and runtime
commands refuse catalog schemas 1 through 25 with
`This state directory predates the current tape-log format.` before migration.
State written by an earlier release with library or tape authority but no
`authority-manifest.json` is refused first by daemon startup, rebuild and direct
state opens with `Legacy or unbound authority requires the declared state reset`.
Commands using the runtime configuration loader can report the marker/schema
refusal first. `rem list` validates the catalog without opening state;
`setup`, `doctor`, `drives` and `diagnostics` can warn about a refused catalog
while continuing discovery. `doctor` exits 1 when its catalog check fails.

For an earlier release, stop the daemon and use
`rem reset-catalog --config <PATH> --i-understand-this-erases-the-catalog`.
The reset archives the prior catalog, authority files, library-log directory,
tape logs and configuration snapshot, then installs fresh authority. Preservation
is refused; reinitialize or adopt the approved tapes afterwards. Configuration
and calibration generation allocation survive. See the
[reset procedure](guide-troubleshooting.md#authority-layout-refusals-and-declared-reset).
With current intact authority, `rem rebuild-catalog-from-journals --config <PATH>`
replaces only the catalog projection and preserves both logs.

`state.lock` is a kernel `flock`. Every `rem-daemon`, including a read-only
one, acquires it before opening the API state and holds it for the process
lifetime. Direct standalone `rem` operations and `rem-debug`'s offline
state-mutating subcommands (tape init, pool ops, catalog reset, and similar)
acquire the same lock. A second daemon cannot evade this ownership boundary by
choosing another socket path, and an offline mutation cannot run beside the
daemon. The lock is released automatically if the holding process dies,
regardless of what the file's `pid=`/`host_id=` diagnostics still say. On
startup, a non-read-only daemon also deletes any of its own leftover
`spool-<uuid>.bin` files from a prior unclean exit before resolving the spool
budget.

The library log and tape logs are append-only records; the SQLite
file is a projection that `rem rebuild-catalog-from-journals` can
regenerate from them. The tape itself stays the ultimate authority — its BOT
bootstrap, parity structures, and finalized A/B/C terminal replicas support a
catalog-less scan. TLS material
is read from wherever `[daemon.tls]` points and is never written by the
daemon.
