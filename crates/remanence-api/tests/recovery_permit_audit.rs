//! Guard the sole production proof and installation site of the recovery permit.
use std::fs;
use std::path::Path;

fn sources(dir: &Path, production: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if matches!(name, "tests" | "target" | "tests.rs") || name.ends_with("_tests.rs") {
            continue;
        }
        if path.is_dir() {
            sources(&path, production);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(&path).unwrap();
            if !text.contains("RecoveryWriteProof") && !text.contains("install_recovery_permit") {
                continue;
            }
            let code = production_code(&text);
            if code.contains("RecoveryWriteProof") || code.contains("install_recovery_permit") {
                production.push((path.to_string_lossy().into_owned(), code));
            }
        }
    }
}

// Source audit in the style of append_proof_audit. Keep item boundaries
// across wrapped signatures and attributes, and strip inline block comments.
fn production_code(source: &str) -> String {
    let mut code = String::new();
    let mut comment = 0;
    let mut test = false;
    let mut depth = 0;
    for raw in source.lines() {
        let mut line = String::new();
        let mut chars = raw.chars().peekable();
        let mut quoted = false;
        while let Some(c) = chars.next() {
            match (c, chars.peek(), comment, quoted) {
                ('/', Some('/'), 0, false) => break,
                ('/', Some('*'), _, false) => {
                    chars.next();
                    comment += 1;
                }
                ('*', Some('/'), 1.., _) => {
                    chars.next();
                    comment -= 1;
                }
                (_, _, 1.., _) => (),
                ('"', _, _, _) => quoted = !quoted,
                ('\\', _, _, true) => {
                    chars.next();
                }
                (_, _, _, false) => line.push(c),
                _ => (),
            }
        }
        let mut line = line.trim();
        while let Some(attr) = line.strip_prefix("#[") {
            let Some((annotation, rest)) = attr.split_once(']') else {
                break;
            };
            test |= matches!(
                annotation.replace(' ', "").as_str(),
                "cfg(test)" | "test" | "tokio::test"
            );
            line = rest.trim();
        }
        if test {
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
            if depth == 0 && (line.ends_with('}') || line.ends_with(';')) {
                test = false;
            }
        } else {
            code.push_str(line);
            code.push(' ');
        }
    }
    code.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn recovery_permit_has_one_proof_and_installer() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = vec![];
    sources(&root, &mut files);
    let mut proofs = vec![];
    let mut installs = vec![];
    for (path, code) in &files {
        for item in code.split("unsafe impl ").skip(1) {
            if item
                .split('{')
                .next()
                .unwrap()
                .contains("RecoveryWriteProof")
            {
                proofs.push(path);
            }
        }
        for (i, _) in code.match_indices("install_recovery_permit") {
            if !code[..i].ends_with("fn ")
                && code[i + "install_recovery_permit".len()..]
                    .trim_start()
                    .starts_with('(')
            {
                installs.push(path);
            }
        }
    }
    assert_eq!(proofs.len(), 1, "production recovery proofs {proofs:?}");
    assert!(proofs[0].ends_with("remanence-api/src/write_owner/tail_recovery.rs"));
    assert_eq!(installs, proofs, "production recovery permit calls");

    let io = root.join("remanence-library/src/handle/tape_io");
    let gate = fs::read_to_string(io.join("media_gate.rs")).unwrap();
    let armed = gate
        .split_once("if let Some((_, _, _, generation)) = self.recovery_permit() {")
        .unwrap()
        .1;
    let check = armed
        .split_once("self.check_identity_generation(generation)")
        .unwrap()
        .0;
    assert!(check
        .trim_start()
        .starts_with("if cdb != remanence_scsi::write_filemarks::build_cdb_6(1) {"));
    assert!(check.contains("return Err(MediaDispatchError::NotDispatched("));
    let handle = fs::read_to_string(io.join("mod.rs")).unwrap();
    let immediate = handle
        .split_once("pub fn write_filemarks_immediate(")
        .unwrap()
        .1
        .split("\n    }")
        .next()
        .unwrap();
    assert!(immediate.contains("build_cdb_6_immediate(count)"));
    assert!(immediate.contains("dispatch_media_none(&cdb)"));
    assert_ne!(
        remanence_scsi::write_filemarks::build_cdb_6_immediate(1),
        remanence_scsi::write_filemarks::build_cdb_6(1)
    );
}
