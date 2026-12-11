//! Bounded native-session suffix proofs. Named tails constrain physical command
//! completion; crash-only TornPrefix identities additionally bind every byte.
use super::AdmissionError;
use remanence_library::DriveHandle;
use remanence_state::tape_log::{TailFile, TailFilemark, TailIdentity};
use sha2::{Digest, Sha256};

fn contradiction(detail: &str) -> AdmissionError {
    crate::append_admission::AdmissionError::pending(
        crate::append_admission::AdmissionErrorKind::Unproved(format!(
            "SessionSuffixContradiction: {detail}"
        )),
    )
}

/// Keep a recognised failed READ's prefix without changing its Io refusal kind.
fn read_refusal(
    e: remanence_library::TapeIoError,
    start: u64,
    count: u64,
    aligned: bool,
    head: Vec<Vec<u8>>,
) -> AdmissionError {
    let read = &e.outcome().evidence;
    let record = if super::torn_tail_read(read) || super::timed_out_read(read) {
        let mut record =
            super::TornTailEvidence::partial(start, count, aligned, Vec::new(), head, read.clone());
        if super::timed_out_read(read) {
            record.recognised = super::Recognised::Timeout;
        }
        Some(record)
    } else {
        None
    };
    let error = AdmissionError::from(e);
    match record {
        Some(record) => error.with_torn_tail(record),
        None => error,
    }
}

/// Prove physical EOD at the supplied LBA, keeping recognised READ evidence.
pub(super) fn eod(drive: &mut DriveHandle, size: u32, lba: u64) -> Result<(), AdmissionError> {
    let mut block = vec![0; size as usize];
    match drive.read_block(&mut block) {
        Err(e) if e.is_physical_eod() => Ok(()),
        Err(remanence_library::TapeIoError {
            kind: remanence_library::TapeIoErrorKind::FilemarkEncountered,
            ..
        })
        | Ok(_) => Err(contradiction("unexpected file after named suffix")),
        Err(e) => Err(read_refusal(e, lba, 0, true, Vec::new())),
    }
}

/// An interrupted own closeout must be a byte-for-byte prefix of the checked
/// deterministic encoding, with at most its one closing filemark, then EOD.
pub(super) fn own_closeout(
    drive: &mut DriveHandle,
    blocks: &[Vec<u8>],
    size: u32,
    start: u64,
) -> Result<(u64, bool, [u8; 32]), AdmissionError> {
    let mut block = vec![0; size as usize];
    let mut digest = Sha256::new();
    let mut count = 0;
    let mut head = Vec::new();
    let mut kept_bytes = 0;
    let mut aligned = true;
    for expected in blocks {
        match drive.read_block(&mut block) {
            Err(e) if e.is_physical_eod() => return Ok((count, false, digest.finalize().into())),
            Ok(n) if n == expected.len() && block[..n] == expected[..] => {
                super::TornTailEvidence::keep_block(&mut head, &mut kept_bytes, count, &block[..n]);
                aligned &= n == size as usize;
                digest.update(&block);
                count += 1;
            }
            Ok(_)
            | Err(remanence_library::TapeIoError {
                kind: remanence_library::TapeIoErrorKind::FilemarkEncountered,
                ..
            }) => {
                return Err(contradiction(
                    "closeout sidecar differs from checked encoding",
                ))
            }
            Err(e) => return Err(read_refusal(e, start, count, aligned, head)),
        }
    }
    match drive.read_block(&mut block) {
        Err(e) if e.is_physical_eod() => Ok((count, false, digest.finalize().into())),
        Err(remanence_library::TapeIoError {
            kind: remanence_library::TapeIoErrorKind::FilemarkEncountered,
            ..
        }) => {
            let lba = start + count + 1;
            eod(drive, size, lba).map_err(|mut error| {
                if let Some(record) = &mut error.torn_tail {
                    record.delimiters.push(lba);
                }
                error
            })?;
            Ok((count, true, digest.finalize().into()))
        }
        Ok(_) => Err(contradiction("closeout sidecar exceeds encoded length")),
        Err(e) => Err(read_refusal(e, start, count, aligned, head)),
    }
}

pub(super) fn named_file(
    drive: &mut DriveHandle,
    uuid: &[u8; 16],
    size: u32,
    file: &TailFile,
) -> Result<(bool, u64), AdmissionError> {
    let start = drive.position()?.lba;
    let mut block = vec![0; size as usize];
    let mut first = None;
    let mut kept_head = Vec::new();
    let mut kept_bytes = 0;
    let mut digest = Sha256::new();
    let max = file
        .known_blocks
        .checked_add(file.unknown_blocks)
        .ok_or_else(|| contradiction("tail block overflow"))?;
    let mut count = 0;
    let mark = loop {
        match drive.read_block(&mut block) {
            Ok(n) if n == size as usize && count < max => {
                if first.is_none() {
                    first = Some(block.clone());
                }
                super::TornTailEvidence::keep_block(
                    &mut kept_head,
                    &mut kept_bytes,
                    count,
                    &block[..n],
                );
                digest.update(&block);
                count += 1;
            }
            Ok(_) => return Err(contradiction("tail block count or geometry differs")),
            Err(remanence_library::TapeIoError {
                kind: remanence_library::TapeIoErrorKind::FilemarkEncountered,
                ..
            }) => break true,
            Err(e) if e.is_physical_eod() => break false,
            Err(e) => {
                let read = (super::torn_tail_read(&e.outcome().evidence)
                    || super::timed_out_read(&e.outcome().evidence))
                .then(|| e.outcome().evidence.clone());
                let mut error = AdmissionError::from(e);
                if let Some(read) = read {
                    let timeout = super::timed_out_read(&read);
                    let mut record = super::TornTailEvidence::partial(
                        start,
                        count,
                        true,
                        Vec::new(),
                        kept_head,
                        read,
                    );
                    if timeout {
                        record.recognised = super::Recognised::Timeout;
                    }
                    record.head.observe_named(uuid, size, &file.identity);
                    error = error.with_torn_tail(record);
                }
                return Err(error);
            }
        }
    };
    if count < file.synchronized_blocks
        || (file.synchronized_filemark && !mark)
        || (mark && count != file.known_blocks)
        || (file.filemark == TailFilemark::Absent && mark)
    {
        return Err(contradiction(
            "tail completion differs from recorded command outcomes",
        ));
    }
    let end = drive.position()?.lba;
    match (&file.identity, first) {
        (TailIdentity::TornPrefix(expected), _) => {
            if count != file.known_blocks
                || mark
                || <[u8; 32]>::from(digest.finalize()) != *expected
            {
                return Err(contradiction(
                    "crash torn-prefix digest or boundary differs",
                ));
            }
        }
        (_, None) if file.synchronized_blocks == 0 && !mark => (),
        (TailIdentity::Sidecar(expected), Some(first)) => {
            let header = remanence_parity::sidecar::parse_sidecar_header_block(&first, uuid)
                .map_err(|_| contradiction("named sidecar header is unrecognizable"))?;
            if header.canonical_metadata_hash != *expected {
                return Err(contradiction("named sidecar identity differs"));
            }
        }
        (TailIdentity::Object(expected), Some(first)) => {
            if first.starts_with(b"REMO") {
                let h = remanence_aead::RemObjectHeader::parse(
                    first[..128]
                        .try_into()
                        .map_err(|_| contradiction("short object header"))?,
                )
                .map_err(|_| contradiction("invalid object envelope header"))?;
                if h.object_id != *expected || h.chunk_size != size {
                    return Err(contradiction("named object identity differs"));
                }
            } else {
                crate::catalogless_restore::prove_named_plain_identity(
                    drive, start, count, size, expected, !mark,
                )?;
                drive.locate(end)?;
            }
        }
        _ => return Err(contradiction("empty named file")),
    }
    Ok((mark, end))
}

impl super::TornTailHead {
    /// Decide the named identity once at the failed READ, using only retained bytes.
    pub(crate) fn observe_named(&mut self, uuid: &[u8; 16], size: u32, identity: &TailIdentity) {
        use super::TornTailIdentity::{Differs, Matches, Undecided};
        let Some(first) = self.blocks.first() else {
            return;
        };
        self.identity = match identity {
            TailIdentity::TornPrefix(_) => Undecided,
            TailIdentity::Sidecar(expected) => {
                match remanence_parity::sidecar::parse_sidecar_header_block(first, uuid) {
                    Ok(header) if header.canonical_metadata_hash == *expected => Matches,
                    Ok(_) => Differs {
                        reason: "named sidecar identity differs",
                    },
                    Err(_) => Differs {
                        reason: "named sidecar header is unrecognizable",
                    },
                }
            }
            TailIdentity::Object(expected) => {
                if first.starts_with(b"REMO") {
                    match first.get(..128).and_then(|bytes| bytes.try_into().ok()) {
                        None => Differs {
                            reason: "short object header",
                        },
                        Some(bytes) => match remanence_aead::RemObjectHeader::parse(bytes) {
                            Ok(header)
                                if header.object_id == *expected && header.chunk_size == size =>
                            {
                                Matches
                            }
                            Ok(_) => Differs {
                                reason: "named object identity differs",
                            },
                            Err(_) => Differs {
                                reason: "invalid object envelope header",
                            },
                        },
                    }
                } else {
                    crate::catalogless_restore::parse_plain_identity(
                        crate::catalogless_restore::HeadReader::new(&self.blocks),
                    )
                    .named(expected)
                }
            }
        };
    }
}
