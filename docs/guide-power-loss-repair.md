# After a power cut during a write

<!-- code-anchor: crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-state/src/library_runtime.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-cli/src/standalone_writing.rs @ 1ddd1b55 -->
If the drive loses power while `rem put` or the daemon is writing, the files
committed before the cut are safe and readable. A tape with a torn tail stays
closed for writing until you repair it. `rem tape supersede-tail` inspects the
tape and repairs it only with your confirmation. There is no automatic repair.

<!-- code-anchor: crates/remanence-api/src/write_owner/checkpoint.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-library/src/outcome/mod.rs @ 1ddd1b55 -->
## What the cut leaves on the tape

A tape file ends with a filemark. The drive can still have some of the file
in its buffer. At a barrier, Remanence waits for the buffer to empty onto
the tape and checks the drive's position. It then writes a commit record to
the tape log on the host. Once that record is safely on disk, the files it
covers are committed.

The committed boundary, called C, is the block just after the filemark of
the last committed file. The filemark itself is at C−1.

If the drive loses power partway through the next file, it can leave part of
the file starting at C, with no closing filemark and no end-of-data mark.
This unfinished end is a torn tail. A READ there can take minutes and fail
with `03/11/00`. A SPACE, which asks the drive to skip to the next filemark,
can search for minutes and fail with `03/14/00`. Sometimes the drive can
read nothing at all at C.

The files from C onwards are uncommitted. Keep the original of the object
you were writing. You need to write it again.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/lib.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/top.rs crates/remanence-api/src/append_admission.rs crates/remanence-api/src/mount_support.rs crates/remanence-api/src/tape_admission.rs crates/remanence-api/src/pool_write/selection.rs crates/remanence-library/src/handle/tape_io/mod.rs crates/remanence-library/src/outcome/mod.rs @ 1ddd1b55 -->
## What you see

When `rem put` next tries to write to the tape, the drive first has to find
the end of the recording. If that check fails, the diagnostic can begin
`append suffix at LBA` or `tape identity invalidated`. If the READ times out,
the diagnostic begins with these words, where N is the block address.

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

Remanence records a tape-I/O fence with cause `append_admission_refused`.
A fence keeps the tape closed for writing across restarts. On a standalone
drive, a later attempt to write can give this refusal.

```text
write blocked by active tape-I/O fence <ID>: <reason>; evidence: <evidence>; this fence is not released: recover the tape's tail with `rem tape supersede-tail`, withdraw the tape with `rem tape retire`, or start from a newer copy of the state directory
```

In the evidence, `boundary_lba` is C and `failing_lba` is where the READ
failed. The `kind` tells you why the write stopped.

- `torn-end` means the drive reports a medium error at or beyond C.
- `damaged-filemark` means the last committed filemark does not read.
- `timeout` means the drive gives no answer within the time limit.

On a standalone drive, `rem tape quarantine list` shows the fence. In a
library, look in `rem top`, `rem catalog tapes --json` or
`rem daemon health --json`. The pool moves on to another eligible tape if
one is available. Later writes skip the fenced tape before mounting it.

If you find this fence in the morning, you can wait without losing any
committed files. This fence alone leaves the tape open for reads.

<!-- code-anchor: crates/remanence-api/src/tape_admission.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-cli/src/lib.rs @ 1ddd1b55 -->
## What not to do

- Do not erase or initialize the cartridge or issue an ERASE by hand.
  A write at the wrong position can destroy committed files.
- Do not try `rem tape quarantine release`. Remanence refuses release for
  this cause because it still has to prove where writing can safely resume.
- Do not put back an older copy of the state directory to clear the refusal.
  Its boundary can fall before files you have since committed, so the repair
  refuses restored state with `TornTailRestoredState`.

<!-- code-anchor: crates/remanence-cli/src/lib.rs crates/remanence-cli/src/standalone.rs crates/remanence-state/src/library_runtime.rs @ 1ddd1b55 -->
## If you need the files now

You can read committed files with `rem get` before repairing the tape.
On a standalone drive, `rem tape restore --scan --out rescued` looks for
files from the beginning of the tape. A scan can stop at an unreadable
filemark before extraction starts. Check the report and the files you
recover. The [troubleshooting guide](guide-troubleshooting.md#a-standalone-drive-is-missing-or-read-only)
gives the details, including how to read encrypted files.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-api/src/standalone_write.rs crates/remanence-api/src/write_owner/tail_recovery.rs proto/layer5.proto @ 1ddd1b55 -->
## Inspect the tape

Use the same drive and state directory as the interrupted write. In home
mode, give the label or UUID of the loaded tape.

```text
rem tape supersede-tail --acknowledge-tape <LABEL|UUID>
```

For an explicit device, add `--device <PATH> --allow-device <SERIAL>` and
use the same `--config` option if you supplied one to `rem put`.

In a library, give the tape UUID twice and use the same daemon endpoint.

```text
rem tape supersede-tail --tape-uuid <UUID> --ack-tape-uuid <UUID> --endpoint <ENDPOINT>
```

The inspection writes nothing to the tape. To stop after the preview on a
terminal, press Enter at the first prompt. On the repair path an empty line
gives exit status 1 and the following diagnostic.

```text
error: inspection only: nothing was written; supply --confirm-supersede "SUPERSEDE <LABEL>"
```

The first inspection message goes to standard error. A warning
about active fences can precede it.

```text
Looking after the committed boundary. This can take minutes, up to 3,600 s.
```

In this preview of a torn file, angle brackets mark fields that can vary.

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
  object <id>: another copy on tape <label-or-uuid>, latest verification complete at <time>.
Path a repair would take: repair.
One SPACE probed for the closing filemark and crossed none.
C is the committed boundary at block <lba>. The repair will record the end of data again after the filemark at C−1, discarding everything after C.
If an orchestrator wrote this tape, the repair runs on your statement only.
Looking after C on each call can take minutes, up to 3,600 s. Reload time is unmeasured.
Allow 30-77 s each for four long LOCATEs and five REWINDs (six on standalone), measured near BOT on one drive.
The final SPACE to end of data can take up to 3,600 s.
```

The partition and block locate C. The inspection makes one READ there.
It can read a whole block, account for part of one or read nothing.
The two byte counts give what the drive accounts for and what the host
reports receiving. A missing count prints as `unknown`. The head is what
Remanence recognizes in the first bytes. The names on the next line come
from the tape log. They cannot tell you how much reached the tape.

The shape tells you whether the drive finds a torn file, an interrupted
parity closeout sidecar or nothing readable. A sidecar holds parity for
files already written. For either kind of file the inspection looks for
its closing filemark with one SPACE. If the READ returns no data with a
medium error, the inspection sends no SPACE and prints this line.

```text
Whether a filemark or end-of-data mark follows the boundary was not measured.
```

The drive records several blocks and filemarks together in a data set.
Recording the filemark at C−1 again also records the data set that holds it.
That is why the inspection first reads a stretch of saved tape ending at
C−1. It covers at least 256 positions and at least as many positions as
there are blocks in 64 MiB. A position can be a block or a filemark.

The list includes each file with a data block in that stretch. A filemark
alone does not put a file on the list. The condition beside each name tells
you what protects that file if power fails during the repair.

- `parity data; needs no other copy` applies to a parity sidecar or map.
- `another copy on tape <label-or-uuid>, latest verification complete at <time>`
  identifies a committed copy on another eligible tape and gives the time
  of its last verification. The other form ends with
  `latest verification not recorded as complete`. The copy still qualifies.
- `no copy on another tape that a repair may rely on; a repair would need your statement about it`
  means you must still hold the original and say so for this object.
- A condition beginning `not covered by a repair` means the repair refuses
  this kind of file with `TornTailNotCovered`.

`Path a repair would take: repair.` means that confirmation asks Remanence
to discard the uncommitted tail and record a new end at C. Check that you
can do without everything from C onwards before you confirm. The CLI
reference describes the full output for a
[standalone drive](reference-cli.md#rem-tape-supersede-tail-standalone)
and a [library](reference-cli.md#rem-tape-supersede-tail-library).

<!-- code-anchor: crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-api/src/tape_admission.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/torn_tail_inspection.rs @ 1ddd1b55 -->
## What the inspection can find

Checks can refuse before the preview or at confirmation. The table quotes
the way out where the refusal gives one. `rem tape retire` refuses while
parity closeout is due.

| What the tape or the records show | What you see | What to do next |
|---|---|---|
| A file starts at C and has no closing filemark. | `Shape: a torn file at the boundary.` | Check the listed files and confirm the repair. |
| The cut interrupts a parity sidecar while the session is open and closeout is due. | `Shape: an interrupted parity closeout sidecar at the boundary.` | You can confirm the repair. Closeout writes the sidecar again. |
| The READ at C gives a medium error and no bytes. | `Shape: nothing readable at the boundary.` | Check that the state is current before you confirm the repair. |
| The drive finds end of data at C and the append check confirms it. | `Tail to discard:` with an empty list if there are fences to release. | No repair is needed. Confirm the whole end as described below. |
| One or more complete files follow C before the tear. | `CompleteFileAfterCommit` | `Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or retire the tape with rem tape retire (which refuses while parity closeout is due), or wait for a build that can discard them.` |
| The cut interrupts closeout after the session ends with no files named after C. | `TornTailInterruptedCloseout` | `Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or wait for a build that can repair it.` |
| A saved block or filemark does not read. | `TornTailDamagedStretch` | `Copy the tape's files elsewhere, then retire it with rem tape retire (which refuses while parity closeout is due). If supersede-tail already ran on this cartridge since it was loaded, reload it and run supersede-tail again.` |
| The check before writing fails to read the filemark at C−1. | `TornTailDamagedFilemark` | `Copy the tape's files elsewhere, then retire it with rem tape retire.` |
| C is so near the start that the repair could rewrite the tape label. | `TornTailNearBootstrap` | The refusal names the files. `Copy them elsewhere and retire the tape.` |
| The first bytes at C do not belong there or disagree with the file named in the log. | `TornTailForeignHead` | The refusal identifies the conflict and gives no further action. |
| A parity map, index replica or separation extent starts at C. | `TornTailStructuralHead` | `Copy the tape's files elsewhere, then retire it with rem tape retire.` |
| The library log contradicts the tape log. | `TornTailContradicted` | `restore the exact log or retire the tape` |
| You report a restore from an older copy, or a closed session names no files after C and no closeout is due. | `TornTailRestoredState` or `TornTailIneligible: the session ended at LBA N naming no files after it, as happens after a restore from an older copy of the state` | `The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory.` |
| A fence has another cause. | `TornTailFenced` | `the repair runs only while every fence on the tape refuses appends; nothing was written.` |
| A drive answer is inconclusive. | `TornTailUnclassified` | The refusal gives the command, block and answer. It ends with `nothing was written.` |

For a whole end, the command prints `Tail to discard: <findings>` on
standard error. If the list is empty and the end at C is proved, the prompt
is `Type "SUPERSEDE <LABEL>" to discard this tail:`. Confirmation releases
the eligible fences without writing to the tape. Through the daemon, the
answer is `Tape <uuid> tail superseded; append is available.` On a standalone
drive the result lists `discarded_object_ids`, which is empty in this case.
If there is nothing to release or discard, the command can instead report
`no foreign tail requires superseding`.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-cli/src/standalone.rs crates/remanence-cli/src/standalone_writing.rs crates/remanence-cli/src/put.rs crates/remanence-api/src/standalone_write.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-api/src/write_owner/write_session.rs @ 1ddd1b55 -->
## Repair the tape

If you stopped after inspection, run the same command again. Read the fresh
preview. On either route the questions for a repair come in this order.

```text
Type "SUPERSEDE <LABEL>" to confirm this repair.
Was the state restored from an older copy? (no/yes)
Do you hold the original of object <id>? (yes/no)
```

1. Type `SUPERSEDE <LABEL>` exactly as shown, without the quotation marks.
   The prompt uses the UUID if the tape has no label.
2. Answer `no` only if the state directory has not been restored from an
   older copy since this tape was last written. Answering `yes` stops the
   repair. If you are unsure, leave the tape closed for writing.
3. For each object that needs your statement, answer `yes` only if you
   hold the original. Otherwise leave the tape closed for writing.

For a non-interactive run, add `--confirm-supersede "SUPERSEDE <LABEL>"`
and `--restored-state no` only when those are your answers. Use
`--original-held <object-id>` once for each requested object. Supply the
object id alone, without the word `object`. The command still obtains a
preview before it sends your answers.

If confirmation fails, follow the refusal.

- For `TailPreviewStale`, run the preview again to check the current records.
- For `TailPreviewPathChanged`, run the preview again and check the new path.
- For `SupersedeRestoredStateRequired`, give `--restored-state no` or `--restored-state yes`.
- For `TornTailOriginalNeeded`, copy the files elsewhere and retire the tape.
- For `TornTailNotCovered`, copy the files elsewhere and retire the tape.
- For `SupersedeStatementMismatch`, preview again and give only the requested ids.

After confirmation the command makes a second call to carry out the repair.

1. Remanence reads the stretch and checks the end again. It checks the
   records, the path, your answers and the fences on the tape.
2. It sets its own write fence, of kind `repair`. The fence records C and
   a checksum of the saved stretch. Remanence checks that it can record
   the result and records your permission to discard the tail.
3. It unloads and reloads the cartridge and checks its identity. In a
   library the cartridge stays in the drive.
<!-- TO CONFIRM AFTER 4b-3: Check the approach, write, readback, records, release and progress lines on both routes. -->
4. The drive returns to C−1. Remanence checks the position and asks the
   drive to write the closing filemark again. This leaves a fresh end of
   data at C.
5. The drive rewinds and reads the saved stretch again. Remanence compares
   each block and filemark with the reading taken before the write.
6. The drive rewinds again and returns to the last filemark. A READ at C
   must find end of data with no bytes. When the drive goes to end of data
   independently, it must stop at C.
7. The checks on the tape establish success. The drive's answer to the
   write alone cannot establish it. Remanence records the result and
   releases the write fences, its own last.

<!-- TO CONFIRM AFTER 4b-3: Check the success answer and exit status on both routes and the standalone JSON result. -->
A successful repair reports that you can append to the tape again. Wait
for that result before starting another write.

Run `rem put` again. On a standalone drive, unchanged files already
committed report `already_stored` and the command writes the rest. Through
the daemon, submit the uncommitted objects again from their originals.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-chaos/src/model.rs crates/remanence-library/src/transport.rs crates/remanence-api/src/write_owner/tail_recovery.rs @ 1ddd1b55 -->
## How long it takes

Allow about half an hour to an hour for a torn file, or 40 to 50 minutes
if nothing reads at C, plus the reload. These estimates cover one preview
and one confirmed call. The measurements come from one standalone LTO-6
drive. The reload time is unmeasured. Other drives, including LTO-9 drives,
may differ. Stopping and starting over adds another preview.

- Each call rewinds, locates the start of the stretch and reads it. Near
  the beginning of tape, a rewind takes 32 to 77 seconds on this drive.
  A long LOCATE takes 32 to 48 seconds. The stretch takes about a minute.
- At a torn file, the READ takes about six minutes and the search for the
  filemark another four to sixteen minutes on each call. If nothing reads
  at C, the READ alone takes about fifteen minutes and there is no search.
- The repair also reloads, rewinds, locates the filemark and writes it,
  then reads the stretch again and checks the end. The READ that finds the
  new end takes about thirteen seconds. The final SPACE has its own limit.

The limits apply to each drive command. READ, WRITE, WRITE FILEMARKS,
LOCATE and SPACE can each take up to 3,600 seconds. REWIND allows 900
seconds, LOAD and UNLOAD 600 seconds each, and a drive status check 60
seconds. A READ and a SPACE can each use the full hour in a single
inspection. A slow drive can take several hours in all. Leave the command
to finish without interrupting it.

<!-- code-anchor: crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-cli/src/torn_tail_inspection.rs proto/layer5.proto @ 1ddd1b55 -->
## If the power fails again or the repair fails

<!-- TO CONFIRM AFTER 4b-3: Check write and verification failure messages and the second fence's evidence. -->
If the write fails or the check fails, the repair leaves its fence in
place and adds a second fence of kind `repair-failure`. The evidence tells
you which command failed or what the check found.

<!-- TO CONFIRM AFTER 4c: Check the rerun after each interruption, reuse of the fence and acknowledgement, and the fresh preview. -->
If power fails at any point, the tape stays closed for writing and the
fence still allows reads. Remanence cannot accept an unchecked repair as
successful. After an interruption or failure, run `rem tape supersede-tail`
again with the same tape and drive options. Read the new preview before
confirming. If a repair fence is present, the command compares the stretch
with the checksum in the fence. If they agree and the end is still torn,
it can repeat the repair. It reuses any acknowledgement already on record.

<!-- TO CONFIRM AFTER 4c: Check the completion preview, its confirmation and the whole end without an acknowledgement. -->
If the end is whole at C and the repair has your permission on record,
the preview says `Path a repair would take: completion.` The command
checks the tape again, finishes the records and releases the fences
without rewriting the filemark. If the cut came before the permission
went on record and the end is whole, the ordinary whole-end check applies.

<!-- TO CONFIRM AFTER 4c: Check the refusal name, text and action when the saved stretch differs. -->
If the stretch differs from the earlier reading, the command refuses to
continue. A second cut during the write can damage blocks in the last
data set. This is why the repair checks for other copies or asks whether
you hold the originals.

<!-- code-anchor: crates/remanence-cli/src/torn_tail_inspection.rs crates/remanence-cli/src/tape_supersede.rs crates/remanence-library/src/transport.rs @ 1ddd1b55 -->
## A tape written through an orchestrator

An orchestrator does not run this repair. A single search after C can take
an hour, longer than an orchestrator usually allows for a call. Remanence
also has no receipt from the orchestrator for the files to be discarded.

Run `rem tape supersede-tail` yourself through the daemon. Answer the
questions after checking the preview, which includes this line.

```text
If an orchestrator wrote this tape, the repair runs on your statement only.
```

After repair the orchestrator writes the interrupted object from its original.

<!-- code-anchor: crates/remanence-api/src/append_admission.rs crates/remanence-api/src/write_owner/tail_recovery.rs crates/remanence-library/src/outcome/mod.rs crates/remanence-state/src/library_runtime.rs @ 1ddd1b55 -->
## What the repair does not cover

The repair refuses complete files between C and the tear
(`CompleteFileAfterCommit`), a cut closeout after the session ends
(`TornTailInterruptedCloseout`), damage to saved blocks or filemarks
(`TornTailDamagedStretch` or `TornTailDamagedFilemark`) and a boundary too
near the label (`TornTailNearBootstrap`). The write fence still permits
reads. A damaged block itself may be unreadable.

Remanence recognizes a torn end from a failed READ only if the drive
reports sense key 3, a medium error. With another sense key the inspection
can refuse with `TornTailUnclassified`. Other fences can
also prevent reads. See [Tape-I/O fences](guide-troubleshooting.md#tape-io-fences).

<!-- TO CONFIRM AT RELEASE: Check which physical drives have run the command and which measurements cover the write alone. -->
The filemark write has been measured on one standalone LTO-6 drive. Tests
of the command use a simulated drive and virtual libraries.

A UPS that keeps both the drive and the host powered through the outage
prevents this interruption.

<!-- code-anchor: crates/remanence-api/src/write_owner/checkpoint.rs crates/remanence-api/src/write_owner/tail_recovery.rs @ 1ddd1b55 -->
## In plain terms

The drive loses power before it can mark where the recording ends. The
committed files are still there. With your permission, Remanence goes back
to the last file it saved and writes its closing marker again. It checks
that the saved data still matches and the drive can find the end of the
recording before it lets another write begin.
