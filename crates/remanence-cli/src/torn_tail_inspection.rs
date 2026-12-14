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

/// Keep every wire field, including absent byte measurements as JSON null.
pub(crate) fn inspection_json(inspection: &pb::TornTailInspection) -> Value {
    json!({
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
            "read a whole block"
        } else if accounted.as_u64().is_some_and(|n| n > 0) {
            "moved part of a block"
        } else {
            "read nothing"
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
                        display_field(&file["name"]),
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
    out.push_str(if measured {
        "After that block, one SPACE over one filemark crossed none: the file at the boundary has no closing filemark.\n"
    } else {
        "Whether a filemark or end-of-data mark follows the boundary was not measured.\n"
    });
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
