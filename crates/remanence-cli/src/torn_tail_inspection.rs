//! Shared operator wording and inspection projection for both CLI routes.
use remanence_api::pb;
use serde_json::{json, Value};

const E_INSPECT: &str = "inspection only: this build cannot discard this tail; this command changed nothing on the tape";
const E_CONFIRM: &str =
    "SupersedeInspectionOnly: --confirm-supersede cannot discard a torn tail in this build";
const STANDALONE_PUT: &str = "If the drive lost power during a write, `rem tape supersede-tail --acknowledge-tape <label|uuid>`, run with the same drive and state options as this command (such as `--config`, `--device` and `--allow-device`), inspects the tape's suffix at the committed boundary and reports what it finds.";

pub(crate) fn refusal(confirmation_supplied: bool) -> &'static str {
    if confirmation_supplied {
        E_CONFIRM
    } else {
        E_INSPECT
    }
}

pub(crate) fn repair_success(before: pb::TornTailShape, after: pb::TornTailShape) -> String {
    let mut line = "Tape tail repaired. Append is available.".to_owned();
    if before != after {
        let shape = |value| match value {
            pb::TornTailShape::TornFile => "a torn file",
            pb::TornTailShape::CloseoutSidecar => "an interrupted parity closeout sidecar",
            pb::TornTailShape::NothingReadable => "nothing readable at the boundary",
            pb::TornTailShape::Unspecified => "an unclassified tail",
        };
        line.push_str(&format!(
            " The shape changed from {} to {}.",
            shape(before),
            shape(after)
        ));
    }
    line
}

pub(crate) const LOOK_ESTIMATE: &str =
    "Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.";
pub(crate) const REPAIR_ESTIMATE: &str =
    "Looking after C on each call, a READ and a SPACE can each take up to 3,600 s. Reload time is unmeasured.\n\
     The repair also rewinds and locates the tape several times, 30-77 s each, measured near BOT on one drive.\n\
     The final SPACE to end of data can take up to 3,600 s. Allow several hours and do not interrupt the command.";

fn prompt(
    input: &mut dyn std::io::BufRead,
    err: &mut dyn std::io::Write,
    question: &str,
) -> Result<String, String> {
    write!(err, "{question} ")
        .and_then(|_| err.flush())
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    input.read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// A fallback file number never identifies an original, even with a flag.
fn bare_repair_id(name: &str) -> Option<&str> {
    name.strip_prefix("object ").filter(|id| {
        !id.is_empty()
            && id
                .strip_prefix("file ")
                .is_none_or(|n| n.parse::<u64>().is_err())
    })
}

/// One reversible display token. A literal backslash must never introduce
/// the escape for a different id. Flags and confirmation use the raw string.
fn quoted_repair_id(id: &str) -> String {
    let mut token = String::from('"');
    for ch in id.chars() {
        match ch {
            '"' => token.push_str("\\\""),
            '\\' => token.push_str("\\\\"),
            ' '..='~' => token.push(ch),
            _ => token.extend(ch.escape_unicode()),
        }
    }
    token.push('"');
    token
}

/// Use the display name only to ask for a statement. The service checks each
/// bare id against retained placement, including when a name was a fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) fn confirm_repair(
    expected: &str,
    inspection: &pb::TornTailInspection,
    phrase: Option<&str>,
    restored: Option<&str>,
    originals: &[String],
    interactive: bool,
    json_output: bool,
    input: &mut dyn std::io::BufRead,
    err: &mut dyn std::io::Write,
) -> Result<pb::SupersedeRepairConfirmation, String> {
    const PREFIX: &str = "inspection only: nothing was written; ";
    let mut collect = || -> Result<_, String> {
        let phrase = match phrase {
            None if interactive => prompt(
                input,
                err,
                &format!("Type {expected:?} to confirm this repair."),
            )?,
            other => other.unwrap_or_default().to_owned(),
        };
        if phrase.is_empty() {
            return Err(format!("supply --confirm-supersede {expected:?}"));
        }
        let whole = inspection.path() == pb::SupersedePath::WholeEnd;
        let restored_state = if whole {
            pb::RestoredStateAnswer::Unspecified
        } else {
            let answer = match restored {
                None if interactive => prompt(
                    input,
                    err,
                    "Was the state restored from an older copy? (no/yes)",
                )?,
                other => other.unwrap_or_default().to_owned(),
            };
            match answer.as_str() {
                "no" => pb::RestoredStateAnswer::NotRestored,
                "yes" => pb::RestoredStateAnswer::Restored,
                _ => return Err("supply --restored-state no or yes".into()),
            }
        };
        if phrase != expected {
            return Err(format!(
                "--confirm-supersede must match {expected:?} exactly"
            ));
        }
        let mut originals_held = if whole { vec![] } else { originals.to_vec() };
        let mut missing = Vec::new();
        for file in inspection
            .stretch
            .iter()
            .filter(|_| !whole)
            .flat_map(|s| &s.files)
        {
            if file.condition() != pb::TornTailCondition::StatementNeeded {
                continue;
            }
            let Some(id) = bare_repair_id(&file.name) else {
                return Err(
                    "no object id is available for a required --original-held statement".into(),
                );
            };
            if originals_held.iter().any(|held| held == id) {
                continue;
            }
            if interactive
                && prompt(
                    input,
                    err,
                    &format!(
                        "Do you hold the original of object {}? (yes/no)",
                        quoted_repair_id(id)
                    ),
                )? == "yes"
            {
                originals_held.push(id.to_owned());
            } else {
                missing.push(id);
            }
        }
        if !missing.is_empty() {
            let objects = missing
                .iter()
                .map(|id| format!("object {}", quoted_repair_id(id)))
                .collect::<Vec<_>>()
                .join(", ");
            let flags = |display: fn(&str) -> String| {
                missing
                    .iter()
                    .map(|id| format!("--original-held {}", display(id)))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let advice = format!(
                "the repair needs your statement that you hold the original of {objects}. Copy each object you do not hold off this tape first with rem get <id> --out <DIR>, then run this command again: answer yes on a terminal, or supply {} (pass raw ids, without display quoting or escapes)",
                flags(quoted_repair_id)
            );
            if json_output {
                // Keep the existing JSON error even if the diagnostic fails.
                let _ = writeln!(err, "{PREFIX}{advice}");
                return Err(format!("supply {}", flags(|id| display_field(&json!(id)))));
            }
            return Err(advice);
        }
        let reference = inspection
            .native_reference
            .as_ref()
            .filter(|r| {
                r.sequence.is_some()
                    && r.record_digest.as_ref().is_some_and(|d| d.len() == 32)
                    && r.binding.as_ref().is_some_and(|b| {
                        b.session_id.as_ref().is_some_and(|id| id.len() == 16)
                            && b.cursor_partition.is_some()
                            && b.cursor_lba.is_some()
                    })
            })
            .ok_or("preview is missing a complete native reference")?;
        Ok(pb::SupersedeRepairConfirmation {
            preview_reference: Some(reference.clone()),
            restored_state: restored_state as i32,
            originals_held,
            path: inspection.path,
            shape: if whole {
                pb::TornTailShape::Unspecified as i32
            } else {
                inspection.shape
            },
        })
    };
    collect().map_err(|why| format!("{PREFIX}{why}"))
}

/// Keep every wire field, including absent byte measurements as JSON null.
pub(crate) fn inspection_json(inspection: &pb::TornTailInspection) -> Value {
    json!({
        "native_reference": inspection.native_reference.as_ref().map(|reference| json!({
            "sequence": reference.sequence,
            "record_digest": reference.record_digest.as_deref().map(crate::bytes_to_hex),
            "binding": reference.binding.as_ref().map(|binding| json!({
                "session_id": binding.session_id.as_deref().map(crate::bytes_to_hex),
                "cursor_partition": binding.cursor_partition,
                "cursor_lba": binding.cursor_lba,
            })),
        })),
        "rerun": inspection.rerun,
        "site": inspection.site,
        "cursor_partition": inspection.cursor_partition,
        "cursor_lba": inspection.cursor_lba,
        "file_start_lba": inspection.file_start_lba,
        "failing_lba": inspection.failing_lba,
        "blocks_read": inspection.blocks_read,
        "read_sense": inspection.read_sense,
        "accounted_bytes": inspection.accounted_bytes,
        "host_bytes": inspection.host_bytes,
        "head": inspection.head,
        "named_files": inspection.named_files,
        "shape": pb::TornTailShape::try_from(inspection.shape)
            .map(|v| v.as_str_name().trim_start_matches("TORN_TAIL_SHAPE_").to_ascii_lowercase())
            .unwrap_or_else(|_| "unknown".into()),
        "stretch": inspection.stretch.as_ref().map(|stretch| json!({
            "first_position": stretch.first_position,
            "position_count": stretch.position_count,
            "files": stretch.files.iter().map(|file| json!({
                "name": file.name,
                "condition": pb::TornTailCondition::try_from(file.condition)
                    .map(|v| v.as_str_name().trim_start_matches("TORN_TAIL_CONDITION_").to_ascii_lowercase())
                    .unwrap_or_else(|_| "unknown".into()),
                "copy_tape": file.copy_tape,
                "copy_verified_at": file.copy_verified_at,
            })).collect::<Vec<_>>(),
        })),
        "path": pb::SupersedePath::try_from(inspection.path)
            .map(|v| v.as_str_name().trim_start_matches("SUPERSEDE_PATH_").to_ascii_lowercase())
            .unwrap_or_else(|_| "unknown".into()),
    })
}

/// Keep each catalogue value on one display line. JSON retains the exact value.
fn display_field(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or("unknown")
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                '?'
            } else {
                ch
            }
        })
        .collect()
}

fn condition_text(file: &Value) -> String {
    match file["condition"].as_str() {
        Some("parity") => "parity data; needs no other copy".into(),
        Some("copy_elsewhere") => {
            let tape = display_field(&file["copy_tape"]);
            let time = &file["copy_verified_at"];
            if time.is_null() {
                format!("another copy on tape {tape}, latest verification not recorded as complete")
            } else {
                format!("another copy on tape {tape}, latest verification complete at {}", display_field(time))
            }
        }
        Some("statement_needed") => "no copy on another tape that a repair may rely on; a repair would need your statement about it".into(),
        Some("not_covered") => "not covered by a repair in this build".into(),
        _ => "condition not reported".into(),
    }
}

fn count(value: &Value) -> String {
    value
        .as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unknown".into())
}

/// Render the projection made above, also carried by the standalone result.
pub(crate) fn render(tape: &str, inspection: &Value) -> String {
    use std::fmt::Write;
    let text = |key: &str| inspection[key].as_str().unwrap_or_default();
    let sense = text("read_sense");
    let sense = if sense.is_empty() { "none" } else { sense };
    let named = inspection["named_files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let named = if named.is_empty() { "none" } else { &named };
    let site = text("site");
    let mut out = format!(
        "Tape {tape}: inspection only; this command wrote nothing to the tape and discarded nothing.\n\
         Site: {site}.\n\
         Committed boundary: partition {}, block {}.\n",
        inspection["cursor_partition"], inspection["cursor_lba"],
    );
    let lba = &inspection["failing_lba"];
    let accounted = &inspection["accounted_bytes"];
    let bounded = site == "inspection";
    let read = if bounded {
        let result = if inspection["blocks_read"] == 1 {
            "read a whole block".to_owned()
        } else if let Some(n) = accounted.as_u64().filter(|n| *n > 0) {
            format!("failed after accounting for {n} bytes")
        } else {
            "read nothing".to_owned()
        };
        writeln!(
            out,
            "Read at the boundary: one READ at block {lba} {result}; sense {sense}."
        )
        .unwrap();
        "That READ"
    } else {
        writeln!(out, "Suffix read: started at block {}; READ failed at block {lba}; blocks read successfully from the start: {}; sense {sense}.",
            inspection["file_start_lba"], inspection["blocks_read"]).unwrap();
        "Failed READ"
    };
    writeln!(out,
        "{read}: bytes accounted {}; bytes the host reported transferred {}.\n\
         Head observed: {}.\n\
         Files the tape log names after the boundary (from the log, not read from the tape): {named}.",
        count(accounted), count(&inspection["host_bytes"]), text("head"),
    ).unwrap();
    let measured = if bounded {
        let (shape, probed) = match text("shape") {
            "torn_file" => ("a torn file at the boundary", true),
            "closeout_sidecar" => (
                "an interrupted parity closeout sidecar at the boundary",
                true,
            ),
            "nothing_readable" => ("nothing readable at the boundary", false),
            _ => ("not classified", false),
        };
        writeln!(out, "Shape: {shape}.").unwrap();
        let stretch = &inspection["stretch"];
        if stretch.is_null() {
            out.push_str("Saved stretch before the boundary: not reported.\nFiles with data in the stretch: not reported.\n");
        } else {
            writeln!(
                out,
                "Saved stretch before the boundary: {} positions from block {}, all read back.",
                count(&stretch["position_count"]),
                count(&stretch["first_position"])
            )
            .unwrap();
            let files = stretch["files"]
                .as_array()
                .expect("projected stretch files");
            if files.is_empty() {
                out.push_str("Files with data in the stretch: none.\n");
            } else {
                out.push_str("Files with data in the stretch:\n");
                for file in files {
                    writeln!(
                        out,
                        "  {}: {}.",
                        file["name"].as_str().and_then(bare_repair_id).map_or_else(
                            || display_field(&file["name"]),
                            |id| format!("object {}", quoted_repair_id(id)),
                        ),
                        condition_text(file)
                    )
                    .unwrap();
                }
            }
        }
        let path = match text("path") {
            "repair" => "repair",
            "completion" => "completion",
            "whole_end" => "whole end",
            _ => "not stated",
        };
        writeln!(out, "Path a repair would take: {path}.").unwrap();
        probed
    } else {
        false
    };
    if inspection["rerun"] == true {
        let route = match text("path") {
            "repair" => "repair from step 5",
            "completion" => "completion",
            "whole_end" => "whole-end",
            _ => "unknown",
        };
        writeln!(
            out,
            "This is a rerun of an interrupted repair. It will take the {route} path."
        )
        .unwrap();
    }
    out.push_str(
        if bounded
            && matches!(text("path"), "completion" | "whole_end")
            && inspection["rerun"] == true
        {
            "The READ measured end of data at the committed boundary.\n"
        } else if measured {
            "One SPACE probed for the closing filemark and crossed none.\n"
        } else {
            "Whether a filemark or end-of-data mark follows the boundary was not measured.\n"
        },
    );
    if text("path") == "repair" {
        writeln!(out, "C is the committed boundary at block {}. The repair will record the end of data again after the filemark at C−1, discarding everything from C onwards.",inspection["cursor_lba"]).unwrap();
        writeln!(
            out,
            "If an orchestrator wrote this tape, the repair runs on your statement only."
        )
        .unwrap();
        writeln!(out, "{REPAIR_ESTIMATE}").unwrap();
    }
    out
}

fn decorate_put(message: String, sentence: &str) -> String {
    format!("{message}. {sentence}")
}

pub(crate) fn standalone_put_message(message: String) -> String {
    decorate_put(message, STANDALONE_PUT)
}

/// Preserve the daemon error code while decorating only labelled open refusals.
pub(crate) fn daemon_put_error(status: tonic::Status) -> crate::DaemonClientError {
    let marked = remanence_api::status_marks_torn_tail(&status);
    let mut error = crate::status_error(status);
    if marked {
        let sentence = format!(
            "If the drive lost power during a write, `rem tape supersede-tail --tape-uuid <uuid> --ack-tape-uuid <uuid> --endpoint <endpoint>`, with the endpoint this command used (default `{}`), inspects the tape's suffix at the committed boundary and reports what it finds.",
            crate::DEFAULT_DAEMON_ENDPOINT,
        );
        error.message = decorate_put(error.message, &sentence);
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The caller's policy controls prompting and whether input may be read.
    #[test]
    fn plr2bw_fr1_confirm_repair_interactivity() {
        let inspection = pb::TornTailInspection {
            rerun: Some(false),
            native_reference: Some(pb::SupersedeNativeReference {
                sequence: Some(7),
                record_digest: Some(vec![3; 32]),
                binding: Some(pb::supersede_native_reference::SupersedePreviewBinding {
                    session_id: Some(vec![4; 16]),
                    cursor_partition: Some(0),
                    cursor_lba: Some(12),
                }),
            }),
            path: pb::SupersedePath::Repair as i32,
            shape: pb::TornTailShape::TornFile as i32,
            ..Default::default()
        };
        let mut input = std::io::Cursor::new(b"SUPERSEDE TEST\nno\n");
        let mut errors = Vec::new();
        let binding = confirm_for_test(
            "SUPERSEDE TEST",
            &inspection,
            None,
            None,
            &[],
            true,
            false,
            &mut input,
            &mut errors,
        )
        .unwrap();
        assert_eq!(
            binding,
            pb::SupersedeRepairConfirmation {
                preview_reference: inspection.native_reference.clone(),
                restored_state: pb::RestoredStateAnswer::NotRestored as i32,
                originals_held: vec![],
                path: inspection.path,
                shape: inspection.shape,
            }
        );
        assert_eq!(input.position(), input.get_ref().len() as u64);
        let prompts = String::from_utf8(errors).unwrap();
        assert!(prompts.contains("Type \"SUPERSEDE TEST\""));
        assert!(prompts.contains("Was the state restored"));

        struct NoRead;
        impl std::io::Read for NoRead {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("non-interactive read");
            }
        }
        impl std::io::BufRead for NoRead {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                panic!("non-interactive fill_buf");
            }
            fn consume(&mut self, _: usize) {
                panic!("non-interactive consume");
            }
        }
        let error = confirm_for_test(
            "SUPERSEDE TEST",
            &inspection,
            None,
            None,
            &[],
            false,
            false,
            &mut NoRead,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "inspection only: nothing was written; supply --confirm-supersede \"SUPERSEDE TEST\""
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn confirm_for_test(
        expected: &str,
        inspection: &pb::TornTailInspection,
        phrase: Option<&str>,
        restored: Option<&str>,
        originals: &[String],
        interactive: bool,
        json_output: bool,
        input: &mut dyn std::io::BufRead,
        err: &mut dyn std::io::Write,
    ) -> Result<pb::SupersedeRepairConfirmation, String> {
        confirm_repair(
            expected,
            inspection,
            phrase,
            restored,
            originals,
            interactive,
            json_output,
            input,
            err,
        )
    }

    #[test]
    fn repair_id_display() {
        let mut inspection = pb::TornTailInspection {
            site: "inspection".into(),
            path: pb::SupersedePath::Repair as i32,
            native_reference: Some(pb::SupersedeNativeReference {
                sequence: Some(7),
                record_digest: Some(vec![3; 32]),
                binding: Some(pb::supersede_native_reference::SupersedePreviewBinding {
                    session_id: Some(vec![4; 16]),
                    cursor_partition: Some(0),
                    cursor_lba: Some(12),
                }),
            }),
            stretch: Some(pb::TornTailStretch {
                files: vec![pb::TornTailStretchFile {
                    condition: pb::TornTailCondition::StatementNeeded as i32,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut seen = std::collections::BTreeSet::new();
        let confirm = |inspection: &_, originals: &[String], answer: &str| {
            let mut err = Vec::new();
            let result = confirm_for_test(
                "SUPERSEDE TEST",
                inspection,
                Some("SUPERSEDE TEST"),
                Some("no"),
                originals,
                !answer.is_empty(),
                false,
                &mut answer.as_bytes(),
                &mut err,
            );
            (result, String::from_utf8(err).unwrap())
        };
        for (raw, token) in [
            (
                "12345678-1234-4234-8234-123456789abc",
                r#""12345678-1234-4234-8234-123456789abc""#,
            ),
            (" a ", r#"" a ""#),
            ("a\"b", r#""a\"b""#),
            ("a\\b", r#""a\\b""#),
            ("a\nb", r#""a\u{a}b""#),
            (r"a\u{a}b", r#""a\\u{a}b""#),
            ("a?b", r#""a?b""#),
            ("a\rb", r#""a\u{d}b""#),
            ("a\tb", r#""a\u{9}b""#),
            ("a\x1bb", r#""a\u{1b}b""#),
            ("a\x7fb", r#""a\u{7f}b""#),
            ("a\u{85}b", r#""a\u{85}b""#),
            ("a\u{2028}b", r#""a\u{2028}b""#),
            ("a\u{2029}b", r#""a\u{2029}b""#),
            ("a\u{202e}b", r#""a\u{202e}b""#),
            ("a\u{200d}b", r#""a\u{200d}b""#),
            ("a\u{1f680}b", r#""a\u{1f680}b""#),
            ("~é", r#""~\u{e9}""#),
            ("e\u{301}", r#""e\u{301}""#),
        ] {
            let name = format!("object {raw}");
            inspection.stretch.as_mut().unwrap().files[0]
                .name
                .clone_from(&name);
            let value = inspection_json(&inspection);
            let preview = render("TEST", &value);
            let line = preview
                .split_once("Files with data in the stretch:\n")
                .unwrap()
                .1
                .split_once("Path a repair would take:")
                .unwrap()
                .0;
            assert_eq!(line, format!("  object {token}: no copy on another tape that a repair may rely on; a repair would need your statement about it.\n"));
            assert!(token.bytes().all(|b| (32..=126).contains(&b)) && seen.insert(token));
            assert_eq!(value["stretch"]["files"][0]["name"], name);
            let prompt = format!("Do you hold the original of object {token}? (yes/no) ");
            let missing = format!("inspection only: nothing was written; the repair needs your statement that you hold the original of object {token}. Copy each object you do not hold off this tape first with rem get <id> --out <DIR>, then run this command again: answer yes on a terminal, or supply --original-held {token} (pass raw ids, without display quoting or escapes)");
            let (declined, asked) = confirm(&inspection, &[], "no\n");
            assert_eq!(asked, prompt);
            assert_eq!(declined.unwrap_err(), missing);
            let (accepted, asked) = confirm(&inspection, &[], "yes\n");
            assert_eq!(asked, prompt);
            assert_eq!(accepted.unwrap().originals_held, [raw]);
            let (explicit, asked) = confirm(&inspection, &[raw.into()], "");
            assert!(asked.is_empty());
            assert_eq!(explicit.unwrap().originals_held, [raw]);
            assert_eq!(
                confirm(&inspection, &[token.into()], "").0.unwrap_err(),
                missing
            );
            if raw == "a\nb" {
                // A failed stderr write must leave the JSON error intact.
                let masked = confirm_for_test(
                    "SUPERSEDE TEST",
                    &inspection,
                    Some("SUPERSEDE TEST"),
                    Some("no"),
                    &[],
                    false,
                    true,
                    &mut &b""[..],
                    &mut &mut [][..],
                )
                .unwrap_err();
                assert_eq!(
                    masked,
                    "inspection only: nothing was written; supply --original-held a?b"
                );
                assert_eq!(
                    confirm(&inspection, &[r"a\u{a}b".into()], "")
                        .0
                        .unwrap_err(),
                    missing
                );
            }
        }
        for name in [
            "",
            "object ",
            "file 1",
            "object file 1",
            "object file 18446744073709551615",
        ] {
            inspection.stretch.as_mut().unwrap().files[0].name = name.into();
            let preview = render("TEST", &inspection_json(&inspection));
            assert!(preview.contains(&format!("  {name}: no copy on another tape")));
            let id = name.strip_prefix("object ").unwrap_or(name);
            let (answer, asked) = confirm(&inspection, &[id.into()], "yes\n");
            assert!(asked.is_empty());
            assert_eq!(answer.unwrap_err(), "inspection only: nothing was written; no object id is available for a required --original-held statement");
        }
    }
}
