# API reference

## Write sessions

`CheckpointSession` costs a synchronizing barrier and a durable commit record;
it need not end the open parity epoch.
A session close costs the final barrier and commit record, followed by any
remaining short epoch's full sidecar and its closeout barrier under the
recommended session policy.
`CHECKPOINTED` means the Object is durable; parity for its open epoch may follow.
The scope of `caller_object_id` for retry identity is the pool.
A session open does not wait for a drive. When no drive bay can take the tape
because the bays are reserved by other work, the daemon refuses the open with
`FAILED_PRECONDITION` and appends the holders to the message, for example
`no free drive bay available to load cartridge RMJ101L9; held by: drive <SERIAL> held by write session <UUID>`.
The daemon keeps no queue of waiting opens; the client retries the open later.

## Tape-I/O fences

The `LibraryService` service owns readiness quarantine and administrative fence
release. The `Daemon` service provides process health.
These additions extend `proto/layer5.proto` without changing existing field tags.

| RPC | Request | Reply | Authorization |
|---|---|---|---|
| `LibraryService.ReleaseTapeIoFence` | `ReleaseTapeIoFenceRequest`: `quarantine_id`, non-empty `acknowledgment` | `TapeIoFence` | Operation control, the same permission as `CancelOperation` |
| `Daemon.Health` | Empty | `HealthResponse`, including active fence count and records | Read |

`ReleaseTapeIoFence` refuses an empty or whitespace-only acknowledgment with
`INVALID_ARGUMENT` and `acknowledgment must not be empty`. Release requires a
`library:` tape-fence id. An id without a typed source identity is refused with
`FAILED_PRECONDITION` and a message containing
`fence has no typed library source identity`; a bay-scoped drive fence is
refused with a message containing `fence is not tape-scoped`. A standalone
drive hold is refused with `FAILED_PRECONDITION` and a message containing:

```text
fence library:<n> holds standalone drive <serial>; stop the daemon and run `rem tape quarantine release library:<n> --device PATH --allow-device <serial> --ack TEXT` as a standalone command
```

The hold refusal appends no release record. For a typed tape
id with no record, the RPC returns `NOT_FOUND`. A released id returns its
original record unchanged.

A tape-fence release appends `FenceReleased` to the library log with the source
fence reference and acknowledgment, under the authenticated actor. The record
is durable before the catalog row clears. Startup or a repeated release
completes an interrupted projection without a second release event. Tape
admission observes the released catalog row, subject to the normal identity,
readiness and append checks.

`TapeIoFence` contains `fence_id`, `quarantine_id`, `tape_uuid`, optional `barcode`
and `endpoint_key`, `reason`, `state`, `created_at_utc`, `updated_at_utc`, optional
`release_ack`, and optional `evidence_json`. The released record's
`updated_at_utc` is the original library-log release timestamp.

`HealthResponse`, `ListTapesResponse`, and `GetLiveStatusResponse` include
`active_tape_io_fence_count` and repeated `active_tape_io_fences`. The list
includes drive-only fences even when no tape matches a catalog query filter.
Live status refreshes fence records even when the inventory snapshot is cached.
Scoped fences leave the daemon available; an unresolved scope refuses startup.

On mTLS connections, authorization uses the certificate role and audit evidence
identifies the certificate fingerprint. Read-only roles cannot release a fence.

## Errors

Tape and drive failures can reach clients as gRPC `INTERNAL`,
`FAILED_PRECONDITION` or `UNAVAILABLE`. Such a status may carry the
`remanence-retry` metadata label: `transient`, `operator` or `media` describes
what kind of intervention helps. A status without the label gives no such
advice; the label is not promised for every failure or RPC. Among other uses,
`DATA_LOSS` reports a file-digest, manifest-digest or tar-header checksum
mismatch on a verified whole-object read. An audit query also ends with
`DATA_LOSS` if its history walk encounters a damaged library-log segment.

A read-session `ReadObjectRange` or `ReadFile` fails with `INTERNAL` carrying
`remanence-finding: media-damage` when a READ of the object's recorded blocks
reports a medium error, an unrecovered read error, a recorded entity not found,
a blank region, or a record length different from the expected length (a current
incorrect-length indication, ILI). An error the drive reports, or a mismatch
the daemon finds, while positioning to the data is not so classified, nor is a
short transfer reported as good, a filemark, a transport fault, or a hardware
fault (sense key 4) other than an unrecovered read error or a recorded entity
not found. The same status carries `remanence-retry`: `media` when the drive
reports a medium or hardware error, `transient` otherwise (a blank region, or an
ILI alone); the finding's advice holds either way. It means this copy could
not be read here: read another copy. It does not by itself prove the medium is
bad; a dirty head in one drive can give the same answer.

## Appending an object that is already built

`AppendObject` accepts a finished plaintext REM-OBJECT through either canonical
start. Both store its fixed blocks verbatim through the write session. The
session's write role is required.

| Field | `AppendCanonicalPlaintextObjectStart` (streamed) | `AppendCanonicalLocalObjectStart` (local) |
|---|---|---|
| `session_id` | The write session's UUID bytes. | The write session's UUID bytes. |
| `declared_size_bytes` | Nonzero exact object size; the chunks must carry exactly this count. | Nonzero exact size of the local file. |
| `expected_plaintext_digest` | Required `sha256` digest, 32 bytes, of all object bytes. | The same requirement. |
| `source_replay_capability` | `REPLAY_FROM_START`. | No such field. |
| `expected_object_id` | 16 non-nil UUID bytes matching the global PAX header. | The same requirement. |
| `expected_caller_object_id` | Non-empty, not whitespace-only, matching the global PAX header. | The same requirement. |
| `local_source_path` | No such field. | Absolute file path beneath a configured `daemon.local_source_roots` directory. |

The streamed call sends the start, ordered `AppendObjectChunk` messages, then
one `AppendObjectFinish`, and ends the stream. The daemon receives the bytes
into a spool file, hashes them as they arrive, and checks their count and digest.
The local call sends the start, one Finish, and ends the stream; it takes no
chunk, including an empty chunk. In both calls the Finish belongs to the same
session. Its digest, when supplied, must equal the start's; if both Finish
digest encodings are supplied, they must agree.

Any client with the write role can name any regular file beneath an enabled
root that the daemon can link. The daemon trusts its configuration and processes
running as its own user. Configured roots and their ancestors are trusted as
configured. Below the selected root, the daemon opens the file through the
root's held directory handle without following links or crossing a mount. It
requires a regular file of the declared size on the spool's filesystem and
gives itself a second name for the file, a hard link in its spool, from which
it reads. It reads no byte before canonical admission and takes no receive-spool
budget, I/O memory permit or disk admission allowance for that link.

The daemon never writes the file's bytes, renames it, removes the caller's name,
or copies it. Linking changes the file's link count and change time. The caller
must supply a complete file and keep its bytes unchanged until the append
reply. It keeps its name until a checkpoint or close confirms the object
`CHECKPOINTED`. A `WRITTEN` reply is provisional and a failed checkpoint may
require the source again.

For a fresh append, canonical admission reads the file once and checks fixed-block
alignment, layout, regular payload members, member digests, the final manifest,
canonical zero fill, and the embedded object and caller identities. It compares
the digest of all bytes, including padding, with the declaration. It also checks
that the member payload offsets and sizes and the framing bytes around them
match the deterministic writer's output. The entire manifest counts as framing.

Admission rereads the member payloads only if the digest or framing differs,
the file's identity, size, modification time or change time differs across the
read, or the daemon cannot verify the framing or file metadata. On that path
it checks the regenerated digest first, then the raw digest from the first
read. Both must match the declaration before the object's first WRITE.

Opening the session may already have loaded and positioned the tape. While
writing, the daemon hashes the bytes it hands to the drive's staging and checks
the file's end before committing. These digest checks do not read back from tape.

After admission, growth is `INVALID_ARGUMENT`, a digest mismatch is
`FAILED_PRECONDITION`, and a read error, such as a shortened file, is `INTERNAL`.
A read can fail before the object's first WRITE. Nothing of the refused object
is committed. Whether the session ends follows the actor's tape-started decision
for that session's kind: a mounted session uses its actual media-write dispatch
count, and a parity session uses its write-attempt flag. On library nonparity,
the fresh raw-admission mismatch is typed as before-WRITE and preserves the
session and earlier pending batch. Other errors reaching that fallback use the
stream-control evidence, or count as tape-started for a completed spool. A pending
replay conflict returns its error while the session and earlier batch survive.
If the actor classifies the failure as tape-started and discards a pending batch,
the reply is `UNAVAILABLE`; send every earlier `WRITTEN` object in that batch
and the current object again. For a digest mismatch found after admission, after
a cleanly closed, checkpointed prefix and once the refused object has written
its first data record, reopening the same tape puts the next object's first data
record where the refused object's began, both live and after a service restart.
If a canonical parity append fails with that digest mismatch and ends without
attempting any object WRITE, the session and its earlier pending batch survive,
and the caller can append again in that session.

The daemon removes its own name when the append ends, as far as removal succeeds.
A name left by failed removal, a crash, or a request cancelled before the daemon
queued the write is removed by the next writable start's sweep, when that sweep
succeeds. The caller's name survives every route.

A matching local retry of an object already stored, or pending in the same
session, checks the declarations and returns that record without reading the
file's contents. A committed replay preserves tape UUID, tape-file number and
first body LBA; optional global block spans may be absent. A pending replay
preserves batch ID and provisional ordinal. It still validates the stream, opens
and checks the file, and links it; the file must exist and have the declared size. Retry with the same
pool, caller id, object id, input kind, representation, size and digest. A
streamed retry still receives and hashes its chunks. Before each local open,
the daemon compares the configured root's device and inode with its held handle.
A missing or replaced root is refused with the restart text below. A replacement
after that comparison cannot redirect the held handle.

Both starts reply with an `ObjectRecord`. For a fresh canonical copy,
`logical_size_bytes` is the sum of the member sizes, not the stored file's size.

The local start's refusals are listed below. `<path>` is `local_source_path`,
`<root>` a configured root, and `<spool>` the spool directory. Ingress refusals
leave the session open except for a failed stream, missing Finish or deadline.
Refusals below the ingress follow the session behavior described above; before
admission completes they issue no WRITE of the object, though drive health
commands can precede the reply.

| Situation | Code | Message |
|---|---|---|
| No root installed (checked before request fields) | `FAILED_PRECONDITION` | `canonical local start is not enabled: daemon.local_source_roots is empty` |
| First message is none of the three starts | `INVALID_ARGUMENT` | `first AppendObject message must be Start or CanonicalStart` |
| Zero size | `INVALID_ARGUMENT` | `canonical REM object declared_size_bytes must be nonzero` |
| Missing digest | `INVALID_ARGUMENT` | `canonical REM object expected_plaintext_digest is required` |
| Digest algorithm or length invalid | `INVALID_ARGUMENT` | `expected_content_digest.algorithm must be sha256`; `expected_content_digest.value must be 32 bytes` |
| Released session | `NOT_FOUND` | `session not found` |
| Malformed UUID bytes | `INVALID_ARGUMENT` | `<field> must be a 16-byte UUID byte string` |
| Nil object id | `INVALID_ARGUMENT` | `canonical REM object expected_object_id must not be nil` |
| Empty or whitespace-only caller id | `INVALID_ARGUMENT` | `canonical REM object expected_caller_object_id must not be empty` |
| Path empty or not absolute | `INVALID_ARGUMENT` | `canonical local start local_source_path must be an absolute path` |
| Path beneath no root | `FAILED_PRECONDITION` | `local_source_path <path> is not beneath any daemon.local_source_roots directory` |
| Open fails, including a link or mount crossed below the root | `FAILED_PRECONDITION` | `cannot open local_source_path <path> beneath <root> without following links: <os error>` |
| Not a regular file | `FAILED_PRECONDITION` | `local_source_path <path> is not a regular file` |
| Size differs | `INVALID_ARGUMENT` | `canonical REM object file holds <actual> bytes, expected <declared>` |
| Different device | `FAILED_PRECONDITION` | `local_source_path <path> is not on the spool filesystem of <spool>` |
| Link or linked-name inspection fails | `FAILED_PRECONDITION` | `cannot link local_source_path <path> into the spool <spool>: <os error>` |
| Linked name has another identity | `FAILED_PRECONDITION` | `cannot link local_source_path <path> into the spool <spool>: linked file identity differs from opened file` |
| Root missing or replaced since start | `FAILED_PRECONDITION` | `local source root <root> was replaced after the daemon started; restart the daemon` |
| Any chunk | `INVALID_ARGUMENT` | `canonical local start takes no chunks` |
| Second start; second Finish; Finish for another session | `INVALID_ARGUMENT` | `append stream has more than one start message`; `append stream has more than one finish message`; `append stream contains more than one session_id` |
| Missing payload after the start; missing Finish | `INVALID_ARGUMENT` | `append stream message is missing payload`; `append stream must end with Finish` |
| Finish differs from start | `INVALID_ARGUMENT` | `Start and Finish expected_content_sha256 values disagree` |
| Invalid legacy Finish digest; inconsistent Finish encodings | `INVALID_ARGUMENT` | `expected_content_sha256 must be 32 bytes when supplied`; `expected_content_sha256 and expected_content_digest disagree` |
| Admission: malformed object | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM object is malformed: <detail>` |
| Admission: integrity warnings or missing final manifest | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM object requires a valid final manifest and no integrity warnings` |
| Admission: embedded object id differs | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM object_id mismatch: embedded=<uuid>, expected=<uuid>` |
| Admission: embedded caller id differs | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM caller_object_id mismatch: embedded=<debug text>, requested=<debug text>` |
| Admission: non-regular member | `INVALID_ARGUMENT` | `invalid pool write input: canonical daemon ingest currently requires regular payload members; <debug path> is <type>` |
| Admission: layout differs | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM bytes do not match the deterministic layout plan` |
| Admission: regenerated digest differs | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM bytes differ from the deterministic writer output` |
| Admission: raw digest differs after regeneration matches | `FAILED_PRECONDITION`, before the object's first WRITE; session and pending batch survive | `content SHA-256 mismatch: expected <hex>, actual <hex>` |
| Other identity, layout or member admission errors | As for the streamed canonical start | The same canonical admission diagnostic, with `invalid pool write input: ` for invalid input. |
| File grew after admission | `INVALID_ARGUMENT` | `invalid pool write input: canonical plaintext REM object grew after admission` |
| After admission: bytes handed to staging hash differently | `FAILED_PRECONDITION` | `content SHA-256 mismatch: expected <hex>, actual <hex>` |
| Read error after admission | `INTERNAL` | `<context> at <spool file>: <os error>` |

A successful whole read with an empty `file_id` of a committed plaintext
canonical copy returns the stored bytes, whichever start stored them; ranges
and failed verification follow the [read rule](#reading-an-object-with-an-empty-file_id).

## Reading an object with an empty file_id

`ReadObjectRange` and `ReadFile` take a `file_id`. A non-empty `file_id` names
one member of the object, and the read returns that member or a range of it. An
empty `file_id` asks for the object, and one rule governs it on both RPCs: the
read returns exactly the bytes whose SHA-256 is the catalogue's recorded content
hash of the object, and is refused otherwise.

The daemon decides from the catalogue alone, for the copy on the read session's
tape. It tries four cases in this order:

| Case | Condition | What the read returns |
| --- | --- | --- |
| 1 | The object has no recorded content hash. | The object's sole payload member, as before this rule. A ranged read of an object that does not have exactly one file row is refused with `FAILED_PRECONDITION` and `empty file_id ranged reads require exactly one object file row; found N`. A whole read of an object with several payload members sends member bytes and then fails with `INTERNAL` and a message containing `object contains N payload entries; single-file restore only`. |
| 2 | The copy is `plaintext`, the object has exactly one file row, and that row's digest equals the content hash. | That member. An unencrypted object appended as one payload with `AppendObjectStart` is this case. |
| 3 | The copy is `plaintext` and its stored digest equals the content hash. | The stored object: every block of the object's tape file, in order. An object appended as built with `AppendCanonicalPlaintextObjectStart` or `AppendCanonicalLocalObjectStart` is this case, whether it has one member or several. |
| 4 | Anything else. | Nothing. The read is refused with `FAILED_PRECONDITION` and `empty file_id read refused: this copy holds no bytes that hash to the object's content hash`. |

A recorded digest counts in cases 2 and 3 only when its recorded algorithm is
`sha256` and it is 32 bytes long. A digest of any other kind equals nothing, so
neither case holds for it. A copy whose representation is `encrypted` or
`unknown`, of an object that has a content hash, is case 4.

A range `[start_byte, end_byte)` on `ReadObjectRange` addresses the byte string
the case returns: the member in cases 1 and 2, and in case 3 the stored object
from the first byte of its tape file. A range is not verified.

`ReadFile`, and `ReadObjectRange` with both offsets zero, are whole reads. In
cases 2 and 3 the daemon hashes the bytes it streams and compares the digest
with the content hash before it ends the stream. If they differ, the stream
ends with `DATA_LOSS` and
`read object: the bytes read do not hash to the object's content hash`. The
bytes have been sent by then, and this status is what tells the client that
they are not the bytes of the content hash.

The refusal of case 4 is decided before any command that moves or reads the
tape. The drive actor then records a health snapshot of the drive, as it does
after every failed read.

`rem-debug archive read` and `rem-debug archive verify` read a tape without the
daemon and do not apply this rule: for a plaintext copy each takes the object's
sole payload member and refuses an object with several, and `archive read`
compares that member with the content hash in its locator, so it does not verify
an object that was appended as built.
