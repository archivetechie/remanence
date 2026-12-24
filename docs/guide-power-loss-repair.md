# After a power cut during a write

<!-- code-anchor: crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-state/src/library_runtime.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/torn_tail_inspection.rs @ a54b3fb6 (checked 2026-12-23) -->
If the drive loses power while `rem put` or the daemon is writing, the files
committed before the cut are safe and readable. The tape stays closed for
writing until you repair it, and nothing is lost by waiting.
`rem tape supersede-tail` inspects the tape and repairs it only with your
confirmation; there is no automatic repair. The repair writes the closing
mark of the last committed file again, and with it a short piece of the
committed data before that mark. So before it acts, it lists the committed
files stored there and asks you about any that have no copy on another tape.

<!-- code-anchor: crates/remanence-api/src/write_owner/checkpoint.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-library/src/outcome/mod.rs @ a54b3fb6 (checked 2026-12-23) -->
## What the cut leaves on the tape

A tape file ends with a filemark. Remanence commits files in groups. Before
each commit it runs a [barrier](reference-glossary.md#barrier): it waits
until the drive has written its buffer to the tape, and checks the drive's
position. It then writes a commit record to the tape log on the host. Once
that record is safely on disk, the files it covers are committed.

The committed boundary, called C, is the block just after the filemark of
the last committed file. The filemark itself is at C−1. In the messages
below, the tape's suffix is everything from C onwards.

If the drive loses power partway through the next file, it can leave part
of that file at C, with no closing filemark and no end-of-data mark. This
unfinished end is a torn tail. A drive that meets it answers slowly and
with errors. A READ there can take minutes and fail with sense data
`03/11/00`, a medium error in which the block could not be read. A SPACE,
which asks the drive to skip to the next filemark, can search for minutes
and fail with `03/14/00`, which means no recorded mark was found. Sometimes
the drive can read nothing at all at C.

The files from C onwards were never committed. Keep the original of the
object that was being written, because it has to be written again.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/lib.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/top.rs crates/remanence-api/src/append_admission.rs crates/remanence-api/src/mount_support.rs crates/remanence-api/src/tape_admission.rs crates/remanence-api/src/pool_write/selection.rs crates/remanence-library/src/handle/tape_io/mod.rs crates/remanence-library/src/outcome/mod.rs crates/remanence-state/src/projector/apply.rs @ a54b3fb6 (checked 2026-12-23) -->
## What you see

When `rem put` next tries to write to the tape, the drive first has to find
the end of the recording. If that check fails, the refusal's diagnostic can
begin `append suffix at LBA` or `tape identity invalidated`. If the drive
does not answer the READ in time, the diagnostic begins with these words,
where N is the block address.

```text
the drive did not answer the READ at LBA N within its time limit;
```

On a standalone drive, `rem put` adds this sentence to the refusal.

```text
If the drive lost power during a write, `rem tape supersede-tail --acknowledge-tape <label|uuid>`, run with the same drive and state options as this command (such as `--config`, `--device` and `--allow-device`), inspects the tape's suffix at the committed boundary and reports what it finds.
```

Through the daemon, the added sentence gives the endpoint option.

```text
If the drive lost power during a write, `rem tape supersede-tail --tape-uuid <uuid> --ack-tape-uuid <uuid> --endpoint <endpoint>`, with the endpoint this command used (default `unix:/var/lib/rem/rem.sock`), inspects the tape's suffix at the committed boundary and reports what it finds.
```

Remanence tries to record a tape-I/O fence with cause
`append_admission_refused`. Check the refusal and the fence list. If recording
fails, do not assume the fence is in place. A recorded fence keeps the tape
closed for writing across restarts. On a
standalone drive, a later attempt to write can give this refusal.

```text
write blocked by active tape-I/O fence <ID>: <reason>; evidence: <evidence>; this fence is not released: recover the tape's tail with `rem tape supersede-tail`, withdraw the tape with `rem tape retire`, or start from a newer copy of the state directory
```

In the evidence, `boundary_lba` is C and `failing_lba` is where the READ
failed. The `kind` says what the check met.

- `torn-end` means the drive reported a medium error at or beyond C.
- `damaged-filemark` means the last committed filemark did not read.
- `timeout` means the drive gave no answer within the time limit.

On a standalone drive, `rem tape quarantine list` shows the fence. In a
library, `rem top` shows a `FENCED` line for the tape, and
`rem catalog tapes --json` and `rem daemon health --json` list the fence
with its quarantine id and its reason, `append_admission_refused`. These
lists do not show the `kind` or C; the inspection below reports C and what
lies there. In a library the pool moves on to another tape that can take
writes, if it has one, and later writes skip the fenced tape before
mounting it.

Repair a torn tape before you finalize it.

If you find this fence in the morning, you can wait without losing any
committed files. With only this fence on the tape, file reads such as
`rem get` proceed. Writing, parity closeout, finalization and the index
reads `rem tape inventory` and `rem tape verify-index` are refused; see
[Tape-I/O fences](guide-troubleshooting.md#tape-io-fences).

<!-- code-anchor: crates/remanence-api/src/tape_admission.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-cli/src/lib.rs @ a54b3fb6 (checked 2026-12-23) -->
## What not to do

- Do not finalize the tape with `rem tape finalize` before it is repaired.
  Once a finalization has begun, `rem tape supersede-tail` refuses to
  repair the tape.
- Do not erase or initialize the cartridge, and do not issue an ERASE or
  any other write by hand. A mark written at the wrong position destroys
  committed files.
- Do not try `rem tape quarantine release`. Remanence refuses to release
  this fence, because it still has to prove where writing can safely
  resume.
- Do not put back an older copy of the state directory to clear the
  refusal. Its boundary can fall before files you have since committed, so
  the repair refuses restored state with `TornTailRestoredState`.

<!-- code-anchor: crates/remanence-cli/src/lib.rs crates/remanence-cli/src/standalone.rs crates/remanence-state/src/library_runtime.rs @ a54b3fb6 (checked 2026-12-23) -->
## If you need the files now

You can read committed files with `rem get` before repairing the tape. On a
standalone drive, `rem tape restore --scan --out rescued` also looks for
files from the beginning of the tape. A scan can stop at an unreadable
filemark before extraction starts, so check the report and the files you
recover. The [troubleshooting guide](guide-troubleshooting.md#a-standalone-drive-is-missing-or-read-only)
gives the details, including how to read encrypted files.

To see which files the state records on the tape, run
`rem list --tape <LABEL>` on a standalone drive, or
`rem catalog tape-files <UUID>` in a library. The inspection names objects
by id. To read one object by its id, give the id to `rem get`, with
`--out <DIR>` on a standalone drive or `--dest <DIR>` in a library.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-api/src/standalone_write.rs crates/remanence-api/src/write_owner/tail_recovery.rs proto/layer5.proto @ a54b3fb6 (checked 2026-12-23) -->
## Inspect the tape

Use the same drive and state directory as the interrupted write. In
[home mode](reference-glossary.md#home-mode), give the label or UUID of the
loaded tape.

```text
rem tape supersede-tail --acknowledge-tape <LABEL|UUID>
```

For an explicit device, add `--device <PATH> --allow-device <SERIAL>`, and
use the same `--config` option if you gave one to `rem put`.

In a library, give the tape UUID twice and use the same daemon endpoint.

```text
rem tape supersede-tail --tape-uuid <UUID> --ack-tape-uuid <UUID> --endpoint <ENDPOINT>
```

The inspection writes nothing to the tape. It first prints this line on
standard error, where "looking after" means looking beyond the boundary. A
warning about active fences can come before it.

```text
Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.
```

The preview follows on standard output. In this preview of a torn file,
angle brackets mark fields that vary.

```text
Tape <uuid>: inspection only; this command wrote nothing to the tape and discarded nothing.
Site: inspection.
Committed boundary: partition <partition>, block <lba>.
Read at the boundary: one READ at block <lba> read a whole block; sense <sense>.
That READ: bytes accounted <accounted>; bytes the host reported transferred <host>.
Head observed: <head>.
Files the tape log names after the boundary (from the log, not read from the tape): <names>.
Shape: a torn file at the boundary.
Saved stretch before the boundary: <count> positions from block <first>, all read back.
Files with data in the stretch:
  object "<id>": another copy on tape <label-or-uuid>, latest verification complete at <time>.
Path a repair would take: repair.
One SPACE probed for the closing filemark and crossed none.
C is the committed boundary at block <lba>. The repair will record the end of data again after the filemark at C−1, discarding everything from C onwards.
If an orchestrator wrote this tape, the repair runs on your statement only.
Looking after C on each call, a READ and a SPACE can each take up to 3,600 s. Reload time is unmeasured.
The repair also rewinds and locates the tape several times, 30-77 s each, measured near BOT on one drive.
The final SPACE to end of data can take up to 3,600 s. Allow several hours and do not interrupt the command.
```

`Site: inspection.` means that the lines come from the inspection at C;
other sites print an eight-line suffix report, which the CLI reference
describes. The partition and block locate C. The inspection makes one READ
there. It can read a whole block, account for part of one, or read nothing.
The two byte counts give what the drive accounts for and what the host
reports receiving; a missing count prints as `unknown`. `Head observed`
describes the first bytes found at C, as far as Remanence recognizes them;
it does not refer to the drive's head. The names on the next line come from
the tape log. They cannot tell you how much of each file reached the tape.

The shape says whether the drive found a torn file, an interrupted parity
closeout sidecar, or nothing readable. A sidecar is the tape file of parity
that protects files already written. Parity closeout is the step that
writes a session's last sidecar, and closeout is due while a session has
files that no sidecar protects yet. For a torn file or a sidecar, the
inspection looks for the closing filemark with one SPACE. If the READ
returns no data with a medium error, the inspection sends no SPACE and
prints this line.

```text
Whether a filemark or end-of-data mark follows the boundary was not measured.
```

The drive records several blocks and filemarks together in a data set.
Writing the filemark at C−1 again also records again the data set that
holds it, and with it the end of the last committed files. A second power
cut during that write could damage those files. That is why the inspection
first reads a stretch of saved tape ending at C−1, and why it lists the
committed files with data in it. The stretch covers at least 256 positions,
and at least as many positions as there are blocks in 64 MiB. A position is
a block or a filemark.

The list includes each file with a data block in that stretch; a filemark
alone does not put a file on the list. These are committed files, not the
object that was being written. The condition beside each name says what
protects that file if power fails during the repair.

- `parity data; needs no other copy` applies to a parity sidecar or map.
- `another copy on tape <label-or-uuid>, latest verification complete at <time>`
  names a candidate committed copy of the same object on another tape,
  and the time of its last complete verification. Confirmation compares
  copies afresh: if that candidate becomes fenced, another eligible copy
  can be chosen before the write. If that
  copy's last verification is not recorded as complete, the line ends with
  `latest verification not recorded as complete`. The candidate can still qualify, and you may want to verify that tape
  before you confirm.
- `no copy on another tape that a repair may rely on; a repair would need your statement about it`
  means the repair asks whether you hold this object's content elsewhere
  (question 3 under [Repair the tape](#repair-the-tape)).
- A condition beginning `not covered by a repair` means the repair refuses
  this kind of file with `TornTailNotCovered`.

`Path a repair would take: repair.` means that confirming asks Remanence to
discard the uncommitted tail and record a new end at C. Check that you can
do without everything from C onwards before you confirm. The line about an
orchestrator matters only for a tape an orchestrator wrote; on a standalone
drive it has no bearing. The last three lines estimate the repair's time,
as [How long it takes](#how-long-it-takes) explains.

The CLI reference describes the full output for a
[standalone drive](reference-cli.md#rem-tape-supersede-tail-standalone)
and a [library](reference-cli.md#rem-tape-supersede-tail-library).

<!-- code-anchor: crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-api/src/write_owner/placement.rs crates/remanence-api/src/tape_admission.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/lib.rs @ a54b3fb6 (checked 2026-12-23) -->
## What the inspection can find

The inspection refusals below come before any write to the tape. A later
`SupersedeReleaseRefused` can mean the rewrite passed its checks and Remanence
published the records but could not release the fences. Read the refusal and
check the next preview.

The append refusal alone leaves committed files readable. An active
`session_suffix_contradiction` fence blocks ordinary library reads. Keep the
tape closed for writing, retire it where permitted or start from a newer state
directory. Restore the exact tape log if the library reports excluded records
that depend on it. Restoring that log alone does not release the fence. See
[Tape-I/O fences](guide-troubleshooting.md#tape-io-fences).
Where a row below gives no other way out,
the way out is the same. Keep the tape closed for writing, or copy its
files elsewhere and then retire it. On a standalone drive,
`rem tape restore --scan` or `rem get` copies the files out; in a library,
`rem get` does. Retiring marks every copy on the tape `missing` in the
catalog, so copy the files first; see
[`rem tape retire`](reference-cli.md#rem-tape-retire).

Retirement refuses with `CloseoutRequired` while parity closeout is due,
and closeout itself is refused while this fence stands. In a library,
`closeout_due` in `rem catalog tapes --json` shows whether closeout is due
for the tape. A tape in that state cannot be retired. Keep it closed for
writing, and copy out the files you need.

| What the tape or the records show | What you see | What to do next |
|---|---|---|
| A file starts at C and has no closing filemark. | `Shape: a torn file at the boundary.` | Check the listed files, then confirm the repair. |
| The cut interrupted a parity sidecar while the session is open and closeout is due. | `Shape: an interrupted parity closeout sidecar at the boundary.` | Confirm the repair. Closeout writes the sidecar again afterwards. |
| The READ at C gives a medium error and no bytes. | `Shape: nothing readable at the boundary.` | Check that the state is current (question 2 under [Repair the tape](#repair-the-tape)), then confirm the repair. |
| The drive finds an ordinary end of data at C, without a repair fence. | `Tail to discard:` | No repair is needed. See [A whole end](#a-whole-end) below. |
| One or more complete files follow C before the tear. | `CompleteFileAfterCommit` | The repair does not discard complete files. Copy the files out, then retire the tape. |
| The cut interrupted closeout after the session ended. | `TornTailInterruptedCloseout` | On a second repair, this message means stop and ask. On a first repair, copy the files out; the refusal names `rem tape restore --scan` on a drive outside a library. Closeout is due, so the tape cannot be retired. Keep it closed for writing. |
| A READ in the saved stretch reports a current medium error, premature physical end of data or a host timeout with unknown completion. | `TornTailDamagedStretch` | Copy the files out, then retire the tape. If `supersede-tail` already ran on this cartridge since it was loaded, the refusal says to reload it and run the command again first. |
| The check before writing could not read the filemark at C−1. | `TornTailDamagedFilemark` | Copy the files out, then retire the tape. |
| C is so near the start that a repair could rewrite the tape label. | `TornTailNearBootstrap` | The refusal names the files there. Copy them out, then retire the tape. |
| The first bytes at C do not belong there, or disagree with the file the log names. | `TornTailForeignHead` | The refusal says what it found. Keep the tape closed for writing, or copy the files out and retire it. |
| A file of the tape's own structure, a parity map or an index file, starts at C. | `TornTailStructuralHead` | Copy the files out, then retire the tape. |
| The library log contradicts the tape's log. | `TornTailContradicted` | The refusal says to restore the exact log or retire the tape. The exact log is the tape's log as the library log recorded it, not an older copy; see [Tape-I/O fences](guide-troubleshooting.md#tape-io-fences). |
| You answer that the state was restored from an older copy, or a closed session names no files after C and no closeout is due. | `TornTailRestoredState`, or `TornTailIneligible: the session ended at LBA N naming no files after it, as happens after a restore from an older copy of the state` | Keep the tape closed for writing, retire it, or start the service from a newer copy of the state directory. |
| The tape carries a fence of another cause. | At repair confirmation, a `session_suffix_contradiction` fence gives `TornTailFenced`. For an unrelated fence in a library, look for `open session blocked by active tape-I/O fence`, `readiness blocked by active tape-I/O fence` or `release the unrelated tape I/O fence before superseding`. On a standalone drive, look for `write blocked by active tape-I/O fence` at entry or `session blocked by active tape-I/O fence` later at placement. | Repair requires every tape fence to be an append refusal. A session-suffix contradiction blocks ordinary library reads. Keep the tape closed for writing, retire it where permitted or start from newer state. For other causes see [Tape-I/O fences](guide-troubleshooting.md#tape-io-fences). |
| A drive answer is inconclusive. | `TornTailUnclassified`, with the command, the block and the answer | The inspection writes nothing, so you can run it again. If the answer repeats, keep the tape closed for writing, or copy the files out and retire it. |

### A whole end

If the drive finds a proper end of data at C, nothing needs repairing. The
command prints `Tail to discard:` on standard error, followed by what a
confirmation would discard. After a power cut the list is empty, and only
the fences remain to be released. If the list is not empty, it names data
after C: account for it first, as the
[troubleshooting guide](guide-troubleshooting.md#a-standalone-drive-is-missing-or-read-only)
describes. The command then asks for the phrase.

```text
Type "SUPERSEDE <LABEL>" to discard this tail:
```

From a script, give `--confirm-supersede "SUPERSEDE <LABEL>"` instead.
Confirming releases the fences without writing to the tape. Through the
daemon the answer is `Tape <uuid> tail superseded; append is available.`
On a standalone drive, ordinary supersession lists `discarded_object_ids`. The
list is empty if only fences remain to be released. If there is nothing to
discard and no fence to
release, the command stops with `no foreign tail requires superseding`.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/put.rs crates/remanence-api/src/standalone_write.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-api/src/write_owner/write_session.rs @ a54b3fb6 (checked 2026-12-23) -->
## Repair the tape

When the preview offers a repair, the command asks three kinds of question
on a terminal, in this order. If you stopped after an earlier preview, run
the same command again and read the fresh preview first.

```text
Type "SUPERSEDE <LABEL>" to confirm this repair.
Was the state restored from an older copy? (no/yes)
Do you hold the original of object "<id>"? (yes/no)
```

1. Type `SUPERSEDE <LABEL>` exactly as shown, without the quotation marks.
   The prompt uses the UUID if the tape has no label. This is your
   confirmation of the repair. To stop here, press Enter: the command
   exits with status 1 and prints
   `error: inspection only: nothing was written; supply --confirm-supersede "SUPERSEDE <LABEL>"`.
2. Answer `no` only if the state directory has not been restored from an
   older copy since this tape was last written. To check, list what the
   state records on the tape (see
   [If you need the files now](#if-you-need-the-files-now)) and look for
   files you know finished writing to this tape before the cut. If some
   are missing, or you cannot tell, answer `yes`. For repair and completion
   the CLI checks a nonempty phrase after the state answer. With the right
   phrase it still asks for missing original-held statements even after `yes`.
   Missing statements stop the command locally. With complete answers, `yes`
   gives `TornTailRestoredState` before the server checks extra IDs. The tape
   stays closed for writing.
3. On a terminal the CLI asks about each required original still missing.
   Look for `a repair would need your statement about it` beside a
   committed file. Answer `yes` only if you hold that object's content
   elsewhere, either the original or a copy you read off this tape with
   `rem get`. If an orchestrator wrote the tape, check that it still holds
   the object. If statements remain missing, the CLI lists them in preview
   order and stops before sending confirmation. Both routes can print
   this error in human output.

   ```text
   error: inspection only: nothing was written; the repair needs your statement that you hold the original of object "a\u{a}b", object "a\\u{a}b". Copy each object you do not hold off this tape first with rem get <id> --out <DIR>, then run this command again: answer yes on a terminal, or supply --original-held "a\u{a}b" --original-held "a\\u{a}b" (pass raw ids, without display quoting or escapes)
   ```

   The saved stretch, question and advice show each available object ID in
   double quotes, even a UUID. Read from left to right. `\"` means a
   quote, `\\` one backslash and `\u{hex}` one Unicode scalar. Other
   printable ASCII characters, including spaces, stay literal. Characters
   outside U+0020–U+007E use lowercase hexadecimal escapes. In the example
   above, the first ID contains a line feed. The second contains a
   backslash followed by the literal text `u{a}`.

For a run without questions, add `--confirm-supersede "SUPERSEDE <LABEL>"`
and `--restored-state no`, only when those are your answers. Give
`--original-held <object-id>` once for each object that needs your
statement. Pass the exact bare ID as one argument per requested object.
When reading a saved-file line, omit the `object ` prefix, strip the
surrounding quotes and decode the escapes. The CLI stops immediately if a
required name lacks that prefix or the ID is empty. It also stops if the
entire ID is `file ` followed by a number that parses as an unsigned
64-bit integer. A flag cannot supply a statement in either case. The command
still obtains a fresh preview.

If that fresh preview offers ordinary discard, the same phrase authorizes that
discard. The CLI sends the new findings automatically and ignores the repair
answers, even `--restored-state yes`. To review those findings before
approving them, confirm interactively.

To inspect only in a script, omit `--confirm-supersede` and use noninteractive
input. For repair and completion the command prints the preview, exits with
status 1 and gives the diagnostic
`inspection only: nothing was written; supply --confirm-supersede "SUPERSEDE <LABEL>"`.
The words `inspection only:` distinguish it from a failure. On a standalone
drive, `--json` sends the preview to standard error and prints one JSON
object whose `status` is `inspection_only`. After parsing JSON, select
entries in `result.inspection.stretch.files` whose `condition` is
`statement_needed`. For each available ID, remove exactly the leading
`object ` from `name` and use the rest unchanged. The library has only
human output. Decode the quoted ID in each `object "<id>":` line that asks
for a statement.

If the confirmation is refused, follow the refusal. None of these writes to
the tape.

- `TailPreviewStale`: the records changed after the preview. Run the
  preview again.
- `TailPreviewPathChanged`: the path changed. Run the preview again and
  read the new path.
- For repair or completion, a missing state answer stops the CLI locally with
  `supply --restored-state no or yes`. The server reports
  `SupersedeRestoredStateRequired` if a request reaches that check without a
  valid answer.
- `TornTailOriginalNeeded` or `TornTailNotCovered`: a listed file has no
  protection the repair accepts. Copy the tape's files elsewhere, then
  retire it.
- `SupersedeStatementMismatch`: an `--original-held` id was not requested.
  Run the preview again and give only the requested ids.

After confirmation the command makes a second call, which carries out the
repair in these steps.

1. Remanence reads the stretch and checks the end again. It checks the
   records, the path, your answers and the fences on the tape.
2. It sets its own write fence, of kind `repair`, which records C and a
   checksum of the saved stretch. Remanence checks that it can record the
   result, then records your confirmation.
3. It unloads and reloads the cartridge and checks its identity. In a
   library the cartridge stays in the drive.
4. The drive returns to C−1. Remanence proves the position and the mounted
   generation, rechecks coverage for every file in the stretch, and asks the
   drive to write the closing filemark again. This leaves a fresh end of
   data at C.
5. The drive rewinds and reads the saved stretch again. Remanence compares
   each block and filemark with the reading taken before the write.
6. The drive rewinds again, locates C−1 and rereads the filemark. A READ at C
   must find physical end of data with zero bytes. Remanence then issues an
   independent SPACE to end of data and checks that the reported partition and
   block address match C.
7. The checks on the tape establish success. The drive's answer to the
   write alone cannot establish it. Remanence records the result and
   finishes a crashed session or records end of data as needed, discards
   suffix records, projects the log and releases eligible write fences,
   its own repair fence last.

On a standalone drive, each call reports its look on standard error. The
confirmed rewrite then reports these phases there, in order:

```text
Reloading and checking the tape.
Locating the committed filemark.
Checking the stretch conditions and writing one filemark.
Reading back the stretch and proving the end of data. SPACE can take up to 3,600 s.
```

The library route streams no phases. It prints the look estimate before the
preview and the repair estimate before the confirmed rewrite, on standard error.
A successful repair exits with status 0 and prints
`Tape tail repaired. Append is available.` on standard output. In a library,
this has the prefix `Tape <uuid>. `. If the shape changed between calls, a
sentence reports the old and new shapes. Standalone JSON has `ok=true` and
`result.repaired=true`, with `tape_log_sequence` and `inspection` under
`result`. Wait for success before you start another write.

Then write the interrupted object again. On a standalone drive, run
`rem put` again: unchanged files already committed report `already_stored`,
and the command writes the rest. Through the daemon, whoever submitted the
write submits it again: you with `rem put`, or the orchestrator from its
original. The object need not wait for the repair. On a standalone drive
you can load another tape that can take writes, and in a library the pool
picks one.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-chaos/src/model.rs crates/remanence-library/src/transport.rs crates/remanence-api/src/write_owner/write_session.rs crates/remanence-api/src/write_owner/placement.rs crates/remanence-api/src/mount.rs crates/remanence-api/src/write_owner/tail_recovery.rs @ a54b3fb6 (checked 2026-12-23) -->
## How long it takes

Allow several hours, and leave the command to finish: do not interrupt it,
and do not give it a short time-out from a script. Each library call reserves
a drive and releases the reservation before returning. When the daemon knows
the home slot, it parks the cartridge. It schedules idle dismount if
`daemon.drive_idle_unload_seconds` is greater than zero. Operator
input separates the preview call from the confirmed call.

The measurements below are components from one standalone LTO-6 drive,
not elapsed command times. Other drives may differ. One invocation with a
preview and confirmed rewrite has 10 explicit rewinds in a library (3 + 7)
and 13 on standalone (one mount + 4 + 8). Each call includes two preparation
rewinds and one inspection rewind. Confirmation adds two after reload and
two for proof. Standalone placement adds another rewind per call.

- Near BOT, a rewind took 32–77 seconds and a long LOCATE 32–48 seconds.
- Reading a stretch took about a minute. A torn-file READ took 368 seconds,
  followed by a SPACE of 259–956 seconds; an unreadable-end READ took 923
  seconds. Each call looks again.
- The cold READ that found the repaired end took 13 seconds.

For N rewinds, an illustrative subtotal adds N × (32–77) seconds, five long
LOCATEs at 32–48 seconds each, three minute-long stretches, the 13-second
cold READ, and two looks: each 368 + (259–956) seconds for a torn file, or
923 seconds for an unreadable end. Rounded illustrative subtotals are
32–64 minutes (torn) or 42–51 minutes (unreadable) in a library; 34–68 or
44–55 minutes on standalone. These exclude reload, write duration, extra
positioning, final SPACE and overhead. Stopping and starting over adds a
fresh preview and its preparation.

The time limits apply to each drive command. READ, WRITE, WRITE FILEMARKS,
LOCATE and SPACE may each take up to an hour; REWIND up to 15 minutes;
LOAD and UNLOAD up to 10 minutes each; and a drive status check up to one
minute. A READ and a SPACE at a torn tail can each use their full hour on
each call, so a drive that answers slowly can take several hours in all.
The preview's last three lines give these limits in short. BOT is the
beginning of tape.

<!-- code-anchor: crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-cli/src/torn_tail_inspection.rs proto/layer5.proto @ a54b3fb6 (checked 2026-12-23) -->
## If the power fails again or the repair fails

If the write or the check after it fails, the repair leaves its fence in
place. Remanence tries to record a second fence of kind `repair-failure` with
the session, boundary, failure, answer and any command evidence. When
Remanence confirms the second fence,
`TornTailRepairFailed: <failure>. <answer>.` identifies `write-filemarks`,
`stretch-differs` or `end-not-proven`. For detected differences it adds lists
of positions and files. Each list holds up to 64 entries and 4,096 bytes,
including any trailing `+N` count of omitted entries. A READ error can stop
the comparison early. The diagnostic reports protection for detected
differences. An unissued write reports `repair WRITE FILEMARKS not issued`
without raising the second fence. If Remanence cannot confirm that fence after
a failure, `TornTailRepairFailed` gives the answer in place of the failure
category, followed by `Cannot confirm durable repair-failure fence`.

On a standalone drive, the command can report an error after it repairs the
tape and releases the last repair fence, leaving a `transfer_error` tape
fence and a separate drive hold. Stop the daemon, check the hardware,
preserve the data and settle inventory, then
[list the holds and release each `library:<n>` ID separately with `--ack`](reference-cli.md#rem-tape-quarantine-standalone)
in the affected state (tape with `--after-settled-inventory` and no
`--force` or `--device`, drive with `--device` and `--allow-device`).

After an interruption or failure, run `rem tape supersede-tail` again with the
same tape and drive options. Check the fences and read the fresh preview
before confirming. Other fences still govern reads. Remanence never accepts an
unchecked repair as successful. If the interruption came before the repair
fence, start over. If release finished before you received the reply, there
may be nothing left to supersede.

With a matching active `repair` fence, Remanence compares the stretch with the
saved checksum. If it matches and the end is still torn and eligible, the
command can repeat the repair even if the earlier write appeared to succeed.
It reuses the fence and any recorded acknowledgement but requires fresh
answers and checks the current path and statements.

Completion requires a matching active repair fence, physical end of data at C
and a recorded acknowledgement for the session. When these checks pass, the
completion preview says `Path a repair would take: completion.` After
confirmation the command rechecks protection, repeats the proof, finishes the
records and releases eligible fences without reloading or writing the filemark
again.
If the matching fence has no recorded acknowledgement, the preview instead
says `Path a repair would take: whole end.` It needs only the exact phrase,
rechecks admission and releases eligible fences without reload or writing.
These bound reruns differ from an ordinary whole end, which has no inspection.

| Rerun path | Fresh answers | Successful answer |
|---|---|---|
| Repair, still torn | Phrase, restored state and requested originals | Tape tail repaired |
| Completion, EOD with acknowledgement | Phrase, restored state and requested originals | Tape tail repaired |
| Whole end, EOD without acknowledgement | Phrase only | Tail superseded |

Both EOD reruns print `The READ measured end of data at the committed boundary.`
The rerun line is `This is a rerun of an interrupted repair. It will take the <route> path.`,
where the route is `repair from step 5`, `completion` or `whole-end`.
Here `repair from step 5` means reload and rewrite again, starting at step 3
under [Repair the tape](#repair-the-tape). Completion reports repair success.
On a bound whole-end rerun, standalone prints
`Tape tail superseded. Append is available.` Its JSON result contains an empty
`discarded_object_ids` list. The library prints the supersession line under
[A whole end](#a-whole-end).

A second cut during the write can damage the end of the last committed
files, in the data set that holds C−1. A current medium error, premature
physical end of data or host READ timeout with unknown completion during the
stretch read gives `TornTailDamagedStretch`. A wrong block length or a data
block at C−1 can give `TornTailIneligible`. Other READ errors can give
`TornTailUnclassified`. After a complete read, Remanence gives this refusal if
the start, position count or checksum differs from the value in the repair
fence.
`TornTailStretchChanged: the stretch differs from the copy taken before the write (fence <n>); the tape stays closed for writing and readable.`
`TornTailDamagedStretch` gives the position kind, LBA and answer. If this
command already ran since loading, reload and
inspect again first. Retirement still refuses while parity closeout is due.
The tape stays closed for writing; other fences still govern reads. Only the files the preview listed in the stretch
can be affected. Each was parity data, had an eligible copy on another tape,
or had an original you said you hold.
Check which copies are current before rescue: the earlier preview named a
candidate and confirmation may have chosen another. Recover the files you
need from a current eligible copy or your original. Copy the tape's other files
elsewhere, then retire it.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-library/src/transport.rs @ a54b3fb6 (checked 2026-12-23) -->
## A tape written through an orchestrator

An orchestrator does not run this repair. A single READ or SPACE after C
can take an hour, longer than an orchestrator usually allows for a call.
Remanence also has no record from the orchestrator that it still holds the
files the repair would discard or put at risk.

Run `rem tape supersede-tail` yourself through the daemon, check the
preview, and answer the questions. On such a tape the repair runs on your
statement, as the preview says.

```text
If an orchestrator wrote this tape, the repair runs on your statement only.
```

Before you answer the question about each listed object, check in the
orchestrator that it still holds that object. The orchestrator writes the
interrupted object again from its original, and the pool can take it on
another tape before the repair.

<!-- code-anchor: crates/remanence-api/src/append_admission.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-library/src/outcome/mod.rs crates/remanence-state/src/library_runtime.rs @ a54b3fb6 (checked 2026-12-23) -->
## What the repair does not cover

The repair refuses complete files between C and the tear
(`CompleteFileAfterCommit`), a cut closeout after the session ends
(`TornTailInterruptedCloseout`), damage to saved blocks or filemarks
(`TornTailDamagedStretch` or `TornTailDamagedFilemark`) and a boundary too
near the label (`TornTailNearBootstrap`). In each case the tape stays
closed for writing and its files stay readable, apart from a damaged block
itself.

Remanence recognizes a torn end from a failed READ only if the drive
reports sense key 3, a medium error. With another sense key the inspection
can refuse with `TornTailUnclassified`. Other fences can also prevent
reads; see [Tape-I/O fences](guide-troubleshooting.md#tape-io-fences).

<!-- TO CONFIRM AT RELEASE: Check which physical drives have run the command and which measurements cover the write alone. -->
Command tests cover a simulated drive and virtual libraries. On one
standalone LTO-6 drive, the measurement covers a manual filemark rewrite.

A UPS that keeps both the drive and the host powered through the outage
prevents this interruption.

<!-- code-anchor: crates/remanence-api/src/write_owner/checkpoint.rs crates/remanence-api/src/write_owner/tail_recovery.rs @ a54b3fb6 (checked 2026-12-23) -->
## In plain terms

The drive loses power before it can mark where the recording ends. The
committed files are still there. With your confirmation, Remanence goes back
to the last file it saved and writes its closing marker again. It checks
that the saved data still matches and the drive can find the end of the
recording before it lets another write begin.
