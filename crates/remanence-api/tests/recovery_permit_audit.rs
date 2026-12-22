//! Guard the sole production proof and installation site of the recovery permit.
use std::fs;
use std::path::Path;

fn sources(root: &Path, dir: &Path, production: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if matches!(name, "tests" | "target" | "tests.rs") || name.ends_with("_tests.rs") {
            continue;
        }
        if path.is_dir() {
            sources(root, &path, production);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(&path).unwrap();
            if !text.contains("RecoveryWriteProof") && !text.contains("install_recovery_permit") {
                continue;
            }
            let code = production_code(&text);
            if code.contains("RecoveryWriteProof") || code.contains("install_recovery_permit") {
                production.push((
                    path.strip_prefix(root)
                        .unwrap()
                        .to_str()
                        .expect("source path must be losslessly UTF-8")
                        .to_owned(),
                    code,
                ));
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
                    line.push(' ');
                }
                ('*', Some('/'), 1.., _) => {
                    chars.next();
                    comment -= 1;
                }
                (_, _, 1.., _) => (),
                ('\'', _, 0, false) => {
                    // A lifetime has no closing quote here; a char has one scalar or escape.
                    let mut probe = chars.clone();
                    let first = probe.next();
                    if first == Some('\\') {
                        probe.next();
                    }
                    if first.is_some() && probe.next() == Some('\'') {
                        chars = probe;
                        line.push(' ');
                    } else {
                        line.push(c);
                    }
                }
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

/// Count every whole identifier and validate its role, retaining useful source context.
fn permit_occurrences(files: &[(String, String)]) -> Result<(), String> {
    let mut found = std::collections::BTreeMap::new();
    for (path, code) in files {
        let mut tokens = Vec::new();
        let mut iter = code.char_indices().peekable();
        while let Some((start, ch)) = iter.next() {
            if ch.is_whitespace() {
                continue;
            }
            let mut end = start + ch.len_utf8();
            if ch.is_alphanumeric() || ch == '_' {
                while let Some(&(i, c)) = iter.peek() {
                    if !(c.is_alphanumeric() || c == '_') {
                        break;
                    }
                    iter.next();
                    end = i + c.len_utf8();
                }
            }
            tokens.push((&code[start..end], start));
        }
        let words = tokens.iter().map(|t| t.0).collect::<Vec<_>>();
        for (i, &(word, start)) in tokens.iter().enumerate() {
            if !matches!(word, "RecoveryWriteProof" | "install_recovery_permit") {
                continue;
            }
            let before = &words[..i];
            let after = &words[i + 1..];
            let role = if after.first() == Some(&"as") {
                None
            } else if word == "install_recovery_permit" {
                if before.ends_with(&["pub", "fn"]) && after.first() == Some(&"(") {
                    Some("installer")
                } else if before.ends_with(&["."]) && after.first() == Some(&"(") {
                    Some("call")
                } else {
                    None
                }
            } else if before.ends_with(&["pub", "unsafe", "trait"]) && after.first() == Some(&"{") {
                Some("trait")
            } else if before.ends_with(&["proof", ":", "impl"])
                && after.first() == Some(&",")
                && before
                    .windows(4)
                    .rposition(|w| w == ["pub", "fn", "install_recovery_permit", "("])
                    .is_some_and(|open| {
                        !before[open + 4..]
                            .iter()
                            .any(|w| matches!(*w, "{" | "}" | ";" | ")"))
                    })
            {
                Some("bound")
            } else if before.ends_with(&["unsafe", "impl", "remanence_library", ":", ":"])
                && after.starts_with(&["for", "RepairProof", "{"])
            {
                Some("impl")
            } else if before.iter().rposition(|w| *w == "{").is_some_and(|open| {
                before[..open].ends_with(&["pub", "use", "handle", ":", ":", "tape_io", ":", ":"])
                    && !before[open..].contains(&"}")
                    && !before[open..].contains(&";")
            }) && before.last() == Some(&",")
                && after.first() == Some(&",")
            {
                Some("export")
            } else {
                None
            };
            let expected = [
                ("remanence-library/src/handle/tape_io/mod.rs", "trait"),
                ("remanence-library/src/handle/tape_io/mod.rs", "installer"),
                ("remanence-library/src/handle/tape_io/mod.rs", "bound"),
                ("remanence-library/src/lib.rs", "export"),
                ("remanence-api/src/write_owner/tail_recovery.rs", "impl"),
                ("remanence-api/src/write_owner/tail_recovery.rs", "call"),
            ];
            let allowed = expected
                .iter()
                .find(|(file, r)| path == file && Some(*r) == role);
            let Some(&(_, role)) = allowed else {
                return Err(format!("{path}: {}", &code[start..]));
            };
            let count = found.entry((path.as_str(), role)).or_insert(0);
            *count += 1;
            if *count > 1 {
                return Err(format!("{path}: duplicate {role}: {}", &code[start..]));
            }
        }
    }
    if found.len() != 6 {
        return Err(format!("missing permit roles: {found:?}"));
    }
    Ok(())
}

#[test]
fn recovery_permit_has_one_proof_and_installer() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = vec![];
    sources(&root, &root, &mut files);
    assert_eq!(permit_occurrences(&files), Ok(()));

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

/// Feed raw planted sources through the same stripping and census as production.
#[test]
fn plr2bw_3fr1_permit_negative_controls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut real = vec![];
    sources(&root, &root, &mut real);
    assert_eq!(permit_occurrences(&real), Ok(()));
    for raw in [
        "unsafe impl<T> remanence_library::RecoveryWriteProof for W<T> {}",
        "use remanence_library::RecoveryWriteProof as P; unsafe impl P for X {}",
        "let f = DriveHandle::install_recovery_permit; f(drive, proof);",
        "drive.install_recovery_permit::<P>(proof)",
        r#"const Q: char = '"'; unsafe impl remanence_library::RecoveryWriteProof for Y {}"#,
    ] {
        let mut files = real.clone();
        files.push(("planted.rs".into(), production_code(raw)));
        let error = permit_occurrences(&files).expect_err(raw);
        assert!(error.contains("planted.rs"), "{error}");
        assert!(
            error.contains("RecoveryWriteProof") || error.contains("install_recovery_permit"),
            "{error}"
        );
    }
    let mut moved_bound = real.clone();
    let (_, code) = moved_bound
        .iter_mut()
        .find(|(path, _)| path == "remanence-library/src/handle/tape_io/mod.rs")
        .unwrap();
    *code = code.replace("proof: impl RecoveryWriteProof,", "proof: Other,");
    code.push_str(" pub fn unrelated(proof: impl RecoveryWriteProof,) {}");
    assert!(
        permit_occurrences(&moved_bound).is_err(),
        "bound moved out of installer"
    );
    assert_eq!(production_code("a/* comment */b"), "a b");
    assert_eq!(
        production_code(r#"const A: char = '\\'; const B: char = '\''; unsafe impl X {}"#),
        "const A: char = ; const B: char = ; unsafe impl X {}"
    );
}

/// Substituting a same-suffix file must not preserve the six-role census.
#[test]
fn plr2bw_3fr2_permit_wrong_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut real = vec![];
    sources(&root, &root, &mut real);
    assert_eq!(permit_occurrences(&real), Ok(()));
    let mut files = real.clone();
    let (_, code) = files
        .iter_mut()
        .find(|(path, _)| path == "remanence-api/src/write_owner/tail_recovery.rs")
        .unwrap();
    assert_eq!(code.matches(".install_recovery_permit(proof)").count(), 1);
    *code = code.replacen(".install_recovery_permit(proof)", "", 1);
    let wrong = "other-remanence-api/src/write_owner/tail_recovery.rs";
    files.push((
        wrong.into(),
        production_code("drive.install_recovery_permit(proof)"),
    ));
    let error = permit_occurrences(&files).expect_err("wrong file must be rejected");
    assert!(error.contains(wrong), "{error}");
    assert!(error.contains("install_recovery_permit"), "{error}");
}
