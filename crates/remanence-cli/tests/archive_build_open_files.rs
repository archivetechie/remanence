//! Archive builds must open inputs at their turn and release each descriptor
//! before the next member, while preserving canonical bytes and CLI errors.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use remanence_aead::RecipientPrivateKey;
use serde_json::Value;
use sha2::{Digest, Sha256};

// Captured from the plaintext production binary at f4940717 during S0.
const GOLDEN_SHA256: &str = "dd2d3b0c951456d2cf2b58b9299c0158a4b646c3aba32065754c98dfa7897bb7";

struct Fixture {
    temp: tempfile::TempDir,
    source_root: PathBuf,
    map: PathBuf,
    out: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source_root = temp.path().join("inputs");
        fs::create_dir(&source_root).unwrap();
        let mut map_text = "archive_path\tsource_path\tsha256\tsize\tingest_item_id\n".to_string();
        for index in 0..300 {
            let name = format!("m{index:03}.bin");
            let path = source_root.join(&name);
            let size = [0, 1, 4_095, 4_096, 20_000][index % 5];
            let payload = vec![(index % 256) as u8; size];
            fs::write(&path, &payload).unwrap();
            map_text.push_str(&format!(
                "{name}\t{}\t{}\t{size}\tmember-{index:03}\n",
                path.display(),
                sha256_hex(&payload),
            ));
        }
        let map = temp.path().join("sources.tsv");
        fs::write(&map, map_text).unwrap();
        let out = temp.path().join("archive.rem-object");
        Self {
            temp,
            source_root,
            map,
            out,
        }
    }

    fn build(&self, limited: bool, encrypted: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rem"));
        command.env("REM_TEST_NO_LIVE_SCSI", "1").args([
            "archive",
            "build",
            "--map",
            self.map.to_str().unwrap(),
            "--source-root",
            self.source_root.to_str().unwrap(),
            "--out",
            self.out.to_str().unwrap(),
            "--chunk-size",
            "4KiB",
            "--object-id",
            "build-open",
            "--caller-object-id",
            "caller-build-open",
            "--manifest-file-id",
            "manifest-build-open",
            "--timestamp",
            "2026-01-01T00:00:00Z",
        ]);
        if encrypted {
            for (name, id, secret, epoch) in
                [("primary", 0x31, 0x51, 0), ("recovery", 0x32, 0x52, 1)]
            {
                let key =
                    RecipientPrivateKey::new([id; 16], format!("build-open-{name}"), [secret; 32])
                        .unwrap();
                let path = self.temp.path().join(format!("{name}.remr"));
                fs::write(&path, key.public_key(epoch).unwrap().serialize().unwrap()).unwrap();
                command.arg("--recipient").arg(path);
            }
        }
        if limited {
            // SAFETY: this pre-exec closure only calls getrlimit/setrlimit in
            // the dedicated child, uses stack storage, and preserves its hard limit.
            unsafe {
                command.pre_exec(|| {
                    let mut limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    limit.rlim_cur = 64;
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let output = command.output().expect("run rem archive build");
        eprintln!(
            "child limited={limited} encrypted={encrypted} exit={}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn succeeded(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "exit={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).expect("build JSON report")
}

#[test]
fn archive_build_t0_plaintext_golden() {
    let fixture = Fixture::new();
    succeeded(&fixture.build(false, false));
    let digest = sha256_hex(&fs::read(&fixture.out).unwrap());
    eprintln!("plaintext sha256={digest}");
    assert_eq!(digest, GOLDEN_SHA256);
}

#[test]
fn archive_build_t1_plaintext_with_64_descriptors() {
    let fixture = Fixture::new();
    succeeded(&fixture.build(true, false));
    assert_eq!(sha256_hex(&fs::read(&fixture.out).unwrap()), GOLDEN_SHA256,);
}

#[test]
fn archive_build_t2_encrypted_with_64_descriptors() {
    let fixture = Fixture::new();
    // S0 also checks that the base's encrypted plaintext digest matches G.
    let unlimited = succeeded(&fixture.build(false, true));
    eprintln!(
        "unlimited encrypted plaintext_digest={}",
        unlimited["plaintext_digest"]
    );
    assert_eq!(unlimited["representation"], "encrypted");
    assert_eq!(unlimited["plaintext_digest"], GOLDEN_SHA256);
    fs::remove_file(&fixture.out).unwrap();

    let report = succeeded(&fixture.build(true, true));
    assert_eq!(report["representation"], "encrypted");
    assert_eq!(report["plaintext_digest"], GOLDEN_SHA256);
}

#[test]
fn archive_build_t3_unreadable_member_keeps_error_and_removes_output() {
    assert_unreadable_member_keeps_error_and_removes_output(false);
}

#[test]
fn archive_build_t3_encrypted_unreadable_member_keeps_error_and_removes_output() {
    assert_unreadable_member_keeps_error_and_removes_output(true);
}

/// Both archive build arms must preserve the open error and remove partial output.
fn assert_unreadable_member_keeps_error_and_removes_output(encrypted: bool) {
    // SAFETY: geteuid has no arguments or memory access requirements.
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "T3 must not run as root: DAC override defeats chmod 000"
    );
    let fixture = Fixture::new();
    let member = fixture.source_root.join("m151.bin");
    let map = fs::read_to_string(&fixture.map).unwrap();
    let row: Vec<_> = map.lines().nth(152).unwrap().split('\t').collect();
    assert_eq!(row[0], "m151.bin");
    assert_eq!(row[3], "1", "T3 must exercise a positive planned size");
    assert_eq!(fs::metadata(&member).unwrap().len(), 1);
    let canonical_member = fs::canonicalize(&member).unwrap();
    fs::set_permissions(&member, fs::Permissions::from_mode(0o000)).unwrap();
    let output = fixture.build(false, encrypted);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "error: open input {}: Permission denied (os error 13)\n",
            canonical_member.display()
        ),
    );
    assert!(!fixture.out.exists(), "failed build published --out");
    let prefix = format!(
        ".{}.tmp.",
        fixture.out.file_name().unwrap().to_str().unwrap()
    );
    for entry in fs::read_dir(fixture.temp.path()).unwrap() {
        assert!(
            !entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .starts_with(&prefix),
            "failed build left its temporary output",
        );
    }
}
