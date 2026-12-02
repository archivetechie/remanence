# Legacy encrypted tape-log evidence

Captured standalone state and virtual FIRST tape, produced by
`legacy_encrypted_evidence_export` against production commit `f4940717`.
The production dispatcher wrote two encrypted objects (both to two fixed test
recipient keys) and one plaintext object, then stopped at the first terminal
media write after durable finalization admission. The keys are test keys only.

The capture ran with `USER` and `LOGNAME` unset and the fixed machine id
`0123456789abcdef0123456789abcdef` bound over `/etc/machine-id`, so the
library log's origin records that id and no host's.

`state/` holds the entire standalone state, excluding lock files (including
`state.lock`) and SQLite `-wal`/`-shm` sidecars. The configured database at
`state/rem/index/rem-state.sqlite` was checkpointed with
`PRAGMA wal_checkpoint(TRUNCATE)` before copying.
In `state/rem/config.toml`, `state/rem/authority-manifest.json` and
`state/rem/authority-format`, `@ROOT@` replaces the VersionFixture temporary
root (the parent of `state/`), both as given and canonical. The loader
substitutes its new canonical root and sets `require_trusted_volume = false`
under `[journal]` in the copy only. Other captured bytes are unchanged.

`tape.records` is a model container, not a tape-log codec. All integers are
unsigned little-endian. Its header is eight magic bytes `LGETAPE1`, then
capacity_bytes (u64), written_bytes (u64), durable_frontier (u64),
block_size (u32), and record count (u64). Records follow in physical order:
tag 0 (u8), length (u32), exact Block bytes; tag 1 (u8), ZeroBlock length
(u32), with no payload bytes; or tag 2 (u8), Filemark, with no length or
payload. There is no trailer. Zero blocks remain sparse.

`expected.json` pins tape/object identities and representations, the intent's
edition digest (hex), edition id, sequence and writer version, and the accepted
request's operation id. UUIDs use hyphenated text. `MANIFEST.tsv` lists the
relative path, byte count and SHA-256 of every other file, including this README.

This evidence is **never regenerated; later orders read it as it is**.
