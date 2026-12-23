//! Inspect daemon drive assignments and close an abandoned read session.
//! A prompt reply is advisory. The client can start another read before close.

use std::{future::Future, io::Write, process::ExitCode, time::Duration};

use serde::Serialize;
use serde_json::json;
use tokio::time::timeout;
use tonic::{transport::Channel, Code, Status};

use crate::{
    bytes_to_uuid_text, connect_daemon, daemon_runtime, finish_daemon_client_result,
    observe_daemon, optional_uuid_text, parse_uuid_bytes, pb, print_json_envelope, timestamp_text,
    tonic_code_name, DaemonClientError, SessionClientCommand,
};

pub(crate) fn run_session_command(
    endpoint: &str,
    json_output: bool,
    busy_after: u64,
    command: &SessionClientCommand,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let runtime = match daemon_runtime() {
        Ok(runtime) => runtime,
        Err(error) => return finish_daemon_client_result(Err(error), json_output, err),
    };
    let limit = Duration::from_secs(busy_after);
    let result = runtime.block_on(async {
        let id = match command {
            SessionClientCommand::List => None,
            SessionClientCommand::Close { session_id } => {
                Some(parse_uuid_bytes(session_id, "session_id")?)
            }
        };
        let (channel, live) = timeout(limit, setup(endpoint, json_output))
            .await
            .map_err(|_| {
                refusal(
                    "daemon_not_answering",
                    format!("rem-daemon did not answer within {busy_after} s."),
                )
            })??;
        match id {
            Some(id) => close(channel, &live, id, limit, json_output, out).await,
            None => list(channel, &live, limit, json_output, out).await,
        }
    });
    let exit = finish_daemon_client_result(result, json_output, err);
    // A resolver thread may outlive the connection deadline.
    runtime.shutdown_background();
    exit
}

fn refusal(code: &'static str, message: String) -> DaemonClientError {
    DaemonClientError {
        code,
        message,
        details: None,
    }
}

async fn setup(
    endpoint: &str,
    json_output: bool,
) -> Result<(Channel, pb::GetLiveStatusResponse), DaemonClientError> {
    let channel = connect_daemon(endpoint).await?;
    observe_daemon(&channel, json_output).await?;
    let live = pb::library_service_client::LibraryServiceClient::new(channel.clone())
        .get_live_status(pb::GetLiveStatusRequest {})
        .await
        .map_err(DaemonClientError::status)?
        .into_inner();
    Ok((channel, live))
}

enum Probe {
    Read(pb::ReadSession),
    Write(Box<pb::WriteSession>),
    Ended,
    Busy,
    Unknown(Status),
}

/// Only a failed precondition on the read lookup calls for a write lookup.
/// A cached write reply can describe a session that already ended.
async fn probe(channel: Channel, session_id: Vec<u8>, limit: Duration) -> Probe {
    use pb::write_session::State::{WriteSessionStateCheckpointed, WriteSessionStateOpen};
    let mut reader =
        pb::read_session_service_client::ReadSessionServiceClient::new(channel.clone());
    let read = reader.get_read_session(pb::GetReadSessionRequest {
        session_id: session_id.clone(),
    });
    match timeout(limit, read).await {
        Ok(Ok(reply)) => return Probe::Read(reply.into_inner()),
        Ok(Err(status)) if status.code() == Code::FailedPrecondition => {}
        Ok(Err(status)) if status.code() == Code::NotFound => return Probe::Ended,
        Ok(Err(status)) => return Probe::Unknown(status),
        Err(_) => return Probe::Busy,
    }
    let mut writer = pb::write_session_service_client::WriteSessionServiceClient::new(channel);
    let write = writer.get_write_session(pb::GetWriteSessionRequest { session_id });
    match timeout(limit, write).await {
        Ok(Ok(reply)) => {
            let session = reply.into_inner();
            match session.state() {
                WriteSessionStateOpen | WriteSessionStateCheckpointed => {
                    Probe::Write(Box::new(session))
                }
                _ => Probe::Ended,
            }
        }
        Ok(Err(status)) if status.code() == Code::NotFound => Probe::Ended,
        Ok(Err(status)) => Probe::Unknown(status),
        Err(_) => Probe::Busy,
    }
}

/// Start all lookups before waiting, preserving the daemon's assignment order.
async fn probe_all<F>(
    ids: impl Iterator<Item = Vec<u8>>,
    lookup: impl Fn(Vec<u8>) -> F,
) -> Result<Vec<Probe>, DaemonClientError>
where
    F: Future<Output = Probe> + Send + 'static,
{
    let tasks: Vec<_> = ids.map(|id| tokio::spawn(lookup(id))).collect();
    let mut replies = Vec::with_capacity(tasks.len());
    for task in tasks {
        replies.push(
            task.await
                .map_err(|error| DaemonClientError::client(error.to_string()))?,
        );
    }
    Ok(replies)
}

#[derive(Serialize)]
struct SessionRow<'a> {
    session_id: String,
    kind: Option<&'static str>,
    state: &'static str,
    library_serial: &'a str,
    bay: u32,
    drive_uuid: Option<String>,
    barcode: Option<&'a str>,
    tape_uuid: Option<String>,
    opened_at: Option<String>,
    #[serde(flatten)]
    write: Option<WriteFields>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Serialize)]
struct WriteFields {
    write_state: &'static str,
    last_checkpoint_at: Option<String>,
    pending_checkpoint_objects: u64,
    pending_checkpoint_bytes: u64,
    objects_committed: u64,
}

fn session_row<'a>(
    live: &'a pb::GetLiveStatusResponse,
    assignment: &'a pb::DriveAssignment,
    id: &[u8],
    reply: Probe,
) -> SessionRow<'a> {
    let barcode = live
        .libraries
        .iter()
        .find(|state| {
            state
                .library
                .as_ref()
                .is_some_and(|lib| lib.library_serial == assignment.library_serial)
        })
        .and_then(|state| {
            state
                .drives
                .iter()
                .find(|drive| drive.element_address == Some(assignment.bay))
        })
        .and_then(|drive| drive.loaded_tape_barcode.as_deref());
    let mut row = SessionRow {
        session_id: bytes_to_uuid_text(id),
        kind: None,
        state: "waiting",
        library_serial: &assignment.library_serial,
        bay: assignment.bay,
        drive_uuid: assignment
            .drive_uuid
            .as_deref()
            .and_then(optional_uuid_text),
        barcode,
        tape_uuid: assignment
            .loaded_tape_uuid
            .as_deref()
            .and_then(optional_uuid_text),
        opened_at: None,
        write: None,
        detail: None,
    };
    match reply {
        Probe::Read(read) => {
            row.kind = Some("read");
            row.tape_uuid = read.tape_uuid.as_deref().and_then(optional_uuid_text);
            row.opened_at = timestamp_text(read.opened_at.as_ref());
        }
        Probe::Write(write) => {
            row.kind = Some("write");
            row.opened_at = timestamp_text(write.opened_at.as_ref());
            row.write = Some(WriteFields {
                write_state: if write.state() == pb::write_session::State::WriteSessionStateOpen {
                    "open"
                } else {
                    "checkpointed"
                },
                last_checkpoint_at: timestamp_text(write.last_checkpoint_at.as_ref()),
                pending_checkpoint_objects: write.pending_checkpoint_objects,
                pending_checkpoint_bytes: write.pending_checkpoint_bytes,
                objects_committed: write.objects_committed,
            });
        }
        Probe::Ended => row.state = "ended",
        Probe::Busy => row.state = "busy",
        Probe::Unknown(status) => {
            row.state = "unknown";
            row.detail = Some(format!(
                "{}: {}",
                tonic_code_name(status.code()),
                status.message()
            ));
        }
    }
    row
}

fn print_row(row: &SessionRow<'_>, out: &mut dyn Write) -> std::io::Result<()> {
    write!(
        out,
        "{} {} {} library={} bay=0x{:04x} barcode={} tape={} opened={}",
        row.session_id,
        row.kind.unwrap_or("-"),
        row.state,
        row.library_serial,
        row.bay,
        row.barcode.unwrap_or("-"),
        row.tape_uuid.as_deref().unwrap_or("-"),
        row.opened_at.as_deref().unwrap_or("-")
    )?;
    if let Some(write) = &row.write {
        write!(
            out,
            " write_state={} last_checkpoint={} pending_objects={}",
            write.write_state,
            write.last_checkpoint_at.as_deref().unwrap_or("-"),
            write.pending_checkpoint_objects
        )?;
    }
    writeln!(out)
}

async fn list(
    channel: Channel,
    live: &pb::GetLiveStatusResponse,
    limit: Duration,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<(), DaemonClientError> {
    let assignments = live
        .drive_assignments
        .iter()
        .filter_map(|a| a.current_session_id.as_ref().map(|id| (a, id)));
    let ids = assignments.clone().map(|(_, id)| id.clone());
    let replies = probe_all(ids, |id| probe(channel.clone(), id, limit)).await?;
    let sessions: Vec<_> = assignments
        .zip(replies)
        .map(|((assignment, id), reply)| session_row(live, assignment, id, reply))
        .collect();
    if json_output {
        print_json_envelope(
            "rem.session.list.v1",
            "list",
            json!({"sessions": sessions}),
            out,
        )?;
    } else if sessions.is_empty() {
        writeln!(out, "(no sessions)")
            .map_err(|error| DaemonClientError::client(error.to_string()))?;
    } else {
        for row in &sessions {
            print_row(row, out).map_err(|error| DaemonClientError::client(error.to_string()))?;
        }
    }
    Ok(())
}

async fn close(
    channel: Channel,
    live: &pb::GetLiveStatusResponse,
    session_id: Vec<u8>,
    limit: Duration,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<(), DaemonClientError> {
    let id = bytes_to_uuid_text(&session_id);
    match probe(channel.clone(), session_id.clone(), limit).await {
        Probe::Busy => Err(refusal("session_busy", format!(
            "session {id} did not answer within {} s, so it may be in use. rem session close acts only on a read session that answers within the deadline. If its client has stopped responding, end that client and try again, or restart rem-daemon.",
            limit.as_secs()
        ))),
        Probe::Write(_) => Err(refusal("write_session_not_closed", format!(
            "session {id} is a write session. rem session close does not end write sessions in this release: ending one can commit pending objects or interrupt an object its client is still sending. To free its drive, restart rem-daemon: on SIGTERM it tries to checkpoint and close each open write session before it exits, and a deadline or failure can leave uncommitted work for recovery. A restart also ends every other session in progress."
        ))),
        Probe::Ended => Err(refusal("session_not_open", format!("session {id} was not found or is no longer open."))),
        Probe::Unknown(status) => Err(DaemonClientError::status(status)),
        Probe::Read(read) => {
            let serial = live.drive_assignments.iter()
                .find(|a| a.current_session_id.as_ref() == Some(&session_id))
                .map(|a| a.library_serial.as_str());
            // The daemon completes a dispatched close even if we disconnect.
            pb::read_session_service_client::ReadSessionServiceClient::new(channel)
                .close_read_session(pb::CloseReadSessionRequest { session_id, idempotency_key: None })
                .await
                .map_err(DaemonClientError::status)?;
            let bay = read.drive_element_address;
            let tape = read.tape_uuid.as_deref().and_then(optional_uuid_text);
            if json_output {
                print_json_envelope("rem.session.close.v1", "item", json!({
                    "session_id": id, "kind": "read", "state": "closed",
                    "library_serial": serial, "bay": bay, "tape_uuid": tape,
                }), out)?;
            } else {
                let bay = bay.map(|value| format!("0x{value:04x}"));
                writeln!(out, "closed read session {id} (library={} bay={} tape={})",
                    serial.unwrap_or("-"), bay.as_deref().unwrap_or("-"), tape.as_deref().unwrap_or("-"))
                    .map_err(|error| DaemonClientError::client(error.to_string()))?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    #[tokio::test]
    async fn session_probes_run_concurrently() {
        let barrier = Arc::new(Barrier::new(2));
        let ids = [vec![1; 16], vec![2; 16]].into_iter();
        let probes = probe_all(ids, |id| {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                Probe::Read(pb::ReadSession {
                    session_id: id,
                    ..Default::default()
                })
            }
        });
        let replies = timeout(Duration::from_secs(5), probes)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replies.len(), 2);
    }
}
