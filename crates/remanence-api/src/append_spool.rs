//! Bounded on-disk staging for one incoming append stream.
//!
//! A spool owns its temporary file until `finish` transfers responsibility to
//! the caller. Dropping an unfinished spool removes the partial file.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) struct Spool {
    file: std::fs::File,
    path: PathBuf,
    written: u64,
    cap: u64,
    keep: bool,
    hasher: Sha256,
}

impl Spool {
    pub(crate) fn create(dir: &Path, cap: u64) -> std::io::Result<Self> {
        let path = dir.join(format!("spool-{}.bin", Uuid::new_v4()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| {
                std::io::Error::new(err.kind(), format!("open {}: {err}", path.display()))
            })?;
        Ok(Self {
            file,
            path,
            written: 0,
            cap,
            keep: false,
            hasher: Sha256::new(),
        })
    }

    pub(crate) fn write_chunk(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let next = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "spool size overflows u64")
            })?;
        if next > self.cap {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("spool size cap exceeded at {}", self.path.display()),
            ));
        }
        self.write_file(bytes).map_err(|err| {
            std::io::Error::new(err.kind(), format!("write {}: {err}", self.path.display()))
        })?;
        self.hasher.update(bytes);
        self.written = next;
        Ok(())
    }

    fn write_file(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(kind) = write_fault::take(&self.path, self.written, bytes.len() as u64) {
            return Err(kind.into());
        }
        self.file.write_all(bytes)
    }

    /// Return the digest of accepted chunks without rereading the spool.
    pub(crate) fn content_sha256(&self) -> [u8; 32] {
        self.hasher.clone().finalize().into()
    }

    pub(crate) fn finish(mut self) -> std::io::Result<PathBuf> {
        self.file.flush().map_err(|err| {
            std::io::Error::new(err.kind(), format!("flush {}: {err}", self.path.display()))
        })?;
        self.keep = true;
        Ok(self.path.clone())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Test-only seam: fail one file write of a spool, as a full disk or any other error
/// would, so that the failure takes the same wrapping as a real one.
#[cfg(test)]
pub(crate) mod write_fault {
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static ARMED: Mutex<Vec<(PathBuf, u64, ErrorKind)>> = Mutex::new(Vec::new());

    /// Fail, once, the write that covers byte `at_byte` of a spool file in `spool_dir`.
    /// Tests give each fixture its own spool directory, so faults do not cross tests.
    pub(crate) fn arm(spool_dir: &Path, at_byte: u64, kind: ErrorKind) {
        ARMED.lock().unwrap_or_else(|err| err.into_inner()).push((
            spool_dir.to_path_buf(),
            at_byte,
            kind,
        ));
    }

    pub(super) fn take(spool_path: &Path, written: u64, len: u64) -> Option<ErrorKind> {
        let dir = spool_path.parent()?;
        let mut armed = ARMED.lock().unwrap_or_else(|err| err.into_inner());
        let index = armed.iter().position(|(armed_dir, at_byte, _)| {
            armed_dir == dir && *at_byte >= written && *at_byte - written < len
        })?;
        Some(armed.remove(index).2)
    }
}
