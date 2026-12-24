//! Explicit daemon-backed tail recovery with a read-only physical preview.
use clap::Args;
use remanence_api::pb;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

#[derive(Args, Debug)]
pub(crate) struct TapeSupersedeArgs {
    /// UUID of the tape whose uncommitted tail will be discarded.
    #[arg(long, alias = "tape")]
    tape_uuid: String,
    /// Repeat the tape UUID to acknowledge the recovery target.
    #[arg(long, alias = "acknowledge-tape")]
    ack_tape_uuid: String,
    /// Supply the exact confirmation phrase returned by the recovery preview.
    #[arg(long)]
    confirm_supersede: Option<String>,
    /// Was this state restored from an older copy?
    #[arg(long, value_parser = ["no", "yes"])]
    restored_state: Option<String>,
    /// State that you hold this original. Repeat for each requested object.
    #[arg(long, value_name = "object-id")]
    original_held: Vec<String>,
    /// Daemon gRPC endpoint.
    #[arg(long, default_value = super::DEFAULT_DAEMON_ENDPOINT)]
    endpoint: String,
}

/// Read typed recovery confirmation through the reader held by CLI dispatch.
pub(crate) fn run(
    args: &TapeSupersedeArgs,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let connection = (|| -> Result<_, String> {
        let tape = uuid::Uuid::parse_str(&args.tape_uuid).map_err(|e| e.to_string())?;
        let ack = uuid::Uuid::parse_str(&args.ack_tape_uuid).map_err(|e| e.to_string())?;
        if tape != ack {
            return Err("--ack-tape-uuid must match --tape-uuid".into());
        }
        let runtime = super::daemon_runtime().map_err(|e| e.message)?;
        let channel = runtime.block_on(super::connect_daemon(&args.endpoint))?;
        Ok((
            tape,
            runtime,
            pb::catalog_client::CatalogClient::new(channel),
        ))
    })();
    match connection {
        Ok((tape, runtime, client)) => run_connected(args, tape, &runtime, client, input, out, err),
        Err(error) => {
            let _ = writeln!(err, "error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Run the preview and confirmation exchange on an already connected catalog.
fn run_connected(
    args: &TapeSupersedeArgs,
    tape: uuid::Uuid,
    runtime: &tokio::runtime::Runtime,
    mut client: pb::catalog_client::CatalogClient<tonic::transport::Channel>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let result = (|| -> Result<(), String> {
        let mut request = pb::SupersedeTailRequest {
            repair: None,
            observed_tape_log_sequence: None,
            tape_uuid: tape.as_bytes().to_vec(),
            ack_tape_uuid: tape.as_bytes().to_vec(),
            confirm_supersede: None,
            expected_found: Vec::new(),
        };
        writeln!(err, "{}", crate::torn_tail_inspection::LOOK_ESTIMATE)
            .map_err(|e| e.to_string())?;
        let preview = runtime
            .block_on(client.supersede_tail(request.clone()))
            .map_err(|e| e.to_string())?
            .into_inner();
        if let Some(inspection) = &preview.inspection {
            write!(
                out,
                "{}",
                crate::torn_tail_inspection::render(
                    &tape.to_string(),
                    &crate::torn_tail_inspection::inspection_json(inspection)
                )
            )
            .map_err(|e| e.to_string())?;
            if !matches!(
                inspection.path(),
                pb::SupersedePath::Repair
                    | pb::SupersedePath::Completion
                    | pb::SupersedePath::WholeEnd
            ) {
                return Err(
                    crate::torn_tail_inspection::refusal(args.confirm_supersede.is_some()).into(),
                );
            }
            out.flush().map_err(|e| e.to_string())?;
            request.repair = Some(crate::torn_tail_inspection::confirm_repair(
                &preview.required_confirmation,
                inspection,
                args.confirm_supersede.as_deref(),
                args.restored_state.as_deref(),
                &args.original_held,
                std::io::stdin().is_terminal(),
                false,
                input,
                err,
            )?);
            if inspection.path() == pb::SupersedePath::Repair {
                writeln!(err, "{}", crate::torn_tail_inspection::REPAIR_ESTIMATE)
                    .map_err(|e| e.to_string())?;
            }
        } else {
            writeln!(err, "Tail to discard: {}", preview.found.join(", "))
                .map_err(|e| e.to_string())?;
            let confirmation = match &args.confirm_supersede {
                Some(value) => value.clone(),
                None => {
                    if !std::io::stdin().is_terminal() {
                        return Err(format!(
                            "non-interactive supersede requires --confirm-supersede {:?}",
                            preview.required_confirmation
                        ));
                    }
                    write!(
                        err,
                        "Type {:?} to discard this tail: ",
                        preview.required_confirmation
                    )
                    .map_err(|e| e.to_string())?;
                    err.flush().map_err(|e| e.to_string())?;
                    let mut line = String::new();
                    input.read_line(&mut line).map_err(|e| e.to_string())?;
                    line.trim_end_matches(['\r', '\n']).to_owned()
                }
            };
            if confirmation != preview.required_confirmation {
                return Err("supersede confirmation did not match".into());
            }
        }
        request.confirm_supersede = Some(preview.required_confirmation);
        request.observed_tape_log_sequence = Some(preview.tape_log_sequence);
        request.expected_found = preview.found;
        let completed = runtime
            .block_on(client.supersede_tail(request))
            .map_err(|e| e.to_string())?
            .into_inner();
        if !completed.completed {
            return Err("daemon did not complete tail recovery".into());
        }
        if let Some(before) = preview
            .inspection
            .filter(|i| i.path() != pb::SupersedePath::WholeEnd)
        {
            let after = completed
                .inspection
                .ok_or("daemon did not return the repair inspection")?;
            return writeln!(
                out,
                "Tape {tape}. {}",
                crate::torn_tail_inspection::repair_success(before.shape(), after.shape())
            )
            .map_err(|e| e.to_string());
        }
        writeln!(out, "Tape {tape} tail superseded; append is available.")
            .map_err(|e| e.to_string())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn library_supersede_routes_to_daemon_and_requires_exact_uuid_acknowledgment() {
        let uuid = "12345678-1234-4234-8234-123456789abc";
        let words = [
            "rem",
            "tape",
            "supersede-tail",
            "--tape-uuid",
            uuid,
            "--ack-tape-uuid",
            uuid,
            "--confirm-supersede",
            "SUPERSEDE LABEL",
        ];
        assert!(!crate::standalone::selected_without_home_config(
            &words
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        ));
        let parsed = crate::Cli::try_parse_from(words).unwrap();
        assert!(matches!(
            parsed.command,
            crate::RemCommand::Tape {
                command: crate::RemTapeCommand::SupersedeTail(_)
            }
        ));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(
            &TapeSupersedeArgs {
                tape_uuid: uuid.into(),
                ack_tape_uuid: uuid::Uuid::nil().to_string(),
                confirm_supersede: None,
                restored_state: None,
                original_held: vec![],
                endpoint: "invalid://must-not-connect".into(),
            },
            &mut std::io::empty(),
            &mut out,
            &mut err,
        );
        assert_eq!(result, ExitCode::FAILURE);
        assert!(String::from_utf8(err).unwrap().contains("must match"));
    }

    // In-memory Catalog service: inspect actual requests without socket access.
    struct TestCatalog {
        requests: std::sync::Arc<std::sync::Mutex<Vec<pb::SupersedeTailRequest>>>,
        preview: pb::SupersedeTailResponse,
        second: Option<pb::SupersedeTailResponse>,
    }

    #[tonic::async_trait]
    impl pb::catalog_server::Catalog for TestCatalog {
        async fn supersede_tail(
            &self,
            request: tonic::Request<pb::SupersedeTailRequest>,
        ) -> Result<tonic::Response<pb::SupersedeTailResponse>, tonic::Status> {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.into_inner());
            let mut reply = self.preview.clone();
            if requests.len() == 2 {
                if let Some(reply) = &self.second {
                    return Ok(tonic::Response::new(reply.clone()));
                }
            }
            if requests.len() == 2 && requests[1].repair.is_some() {
                return Err(Status::failed_precondition(
                    "TornTailRepairFailed: the test server refuses the repair.",
                ));
            }
            reply.completed = requests.len() == 2;
            Ok(tonic::Response::new(reply))
        }
        async fn get_object(
            &self,
            _request: Request<pb::GetObjectRequest>,
        ) -> Result<Response<pb::ObjectRecord>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn list_files_in_object(
            &self,
            _request: Request<pb::ListFilesInObjectRequest>,
        ) -> Result<Response<pb::ListFilesInObjectResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn list_tapes(
            &self,
            _request: Request<pb::ListTapesRequest>,
        ) -> Result<Response<pb::ListTapesResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_tape(
            &self,
            _request: Request<pb::GetTapeRequest>,
        ) -> Result<Response<pb::Tape>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_tape_inventory(
            &self,
            _request: Request<pb::TapeInventoryRequest>,
        ) -> Result<Response<Self::GetTapeInventoryStream>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn start_tape_verification(
            &self,
            _: Request<pb::StartTapeVerificationRequest>,
        ) -> Result<Response<pb::OperationRef>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_tape_verification(
            &self,
            _: Request<pb::GetOperationRequest>,
        ) -> Result<Response<pb::TapeIndexVerification>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn verify_tape_index(
            &self,
            _request: Request<pb::VerifyTapeIndexRequest>,
        ) -> Result<Response<pb::TapeIndexVerification>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn list_tape_files(
            &self,
            _request: Request<pb::ListTapeFilesRequest>,
        ) -> Result<Response<pb::ListTapeFilesResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn list_tape_pools(
            &self,
            _request: Request<pb::ListTapePoolsRequest>,
        ) -> Result<Response<pb::ListTapePoolsResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_tape_pool(
            &self,
            _request: Request<pb::GetTapePoolRequest>,
        ) -> Result<Response<pb::TapePool>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn enumerate_objects(
            &self,
            _request: Request<pb::EnumerateObjectsRequest>,
        ) -> Result<Response<Self::EnumerateObjectsStream>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn find_object_copies(
            &self,
            _request: Request<pb::FindObjectCopiesRequest>,
        ) -> Result<Response<pb::FindObjectCopiesResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn reconcile_tape(
            &self,
            _request: Request<pb::ReconcileTapeRequest>,
        ) -> Result<Response<pb::OperationRef>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn closeout_tape(
            &self,
            _request: Request<pb::CloseoutTapeRequest>,
        ) -> Result<Response<pb::OperationRef>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn finalize_tape(
            &self,
            _request: Request<pb::FinalizeTapeRequest>,
        ) -> Result<Response<pb::TapeFinalization>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_tape_finalization(
            &self,
            _request: Request<pb::GetTapeFinalizationRequest>,
        ) -> Result<Response<pb::TapeFinalization>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_file(
            &self,
            _request: Request<pb::GetFileRequest>,
        ) -> Result<Response<pb::FileRecord>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn enumerate_units(
            &self,
            _request: Request<pb::EnumerateUnitsRequest>,
        ) -> Result<Response<Self::EnumerateUnitsStream>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_catalog_unit(
            &self,
            _request: Request<pb::GetCatalogUnitRequest>,
        ) -> Result<Response<pb::CatalogUnit>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn list_entries_in_unit(
            &self,
            _request: Request<pb::ListEntriesInUnitRequest>,
        ) -> Result<Response<pb::ListEntriesInUnitResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        type GetTapeInventoryStream =
            tokio_stream::Iter<std::vec::IntoIter<Result<pb::TapeInventoryStreamItem, Status>>>;
        type EnumerateObjectsStream =
            tokio_stream::Iter<std::vec::IntoIter<Result<pb::ObjectRecord, Status>>>;
        type EnumerateUnitsStream =
            tokio_stream::Iter<std::vec::IntoIter<Result<pb::CatalogUnit, Status>>>;
    }

    use tonic::{Request, Response, Status};

    fn inspection_preview() -> pb::SupersedeTailResponse {
        pb::SupersedeTailResponse {
            tape_log_sequence: 41,
            inspection: Some(pb::TornTailInspection {
                rerun: None,
                native_reference: None,
                shape: 0,
                stretch: None,
                path: 0,
                site: "open-scan".into(),
                cursor_partition: 2,
                cursor_lba: 100,
                file_start_lba: 100,
                failing_lba: 102,
                blocks_read: 2,
                read_sense: "03/14/00".into(),
                accounted_bytes: Some(524288),
                host_bytes: None,
                head: "object header".into(),
                named_files: vec![],
            }),
            ..Default::default()
        }
    }

    #[test]
    fn plr2br_pathless_inspection_has_null_rerun() {
        let i = inspection_preview().inspection.unwrap();
        let value = crate::torn_tail_inspection::inspection_json(&i);
        assert_eq!(value.get("rerun"), Some(&serde_json::Value::Null));
    }

    fn catalog_exchange(
        preview: pb::SupersedeTailResponse,
        confirmation: Option<&str>,
    ) -> (ExitCode, String, String, Vec<pb::SupersedeTailRequest>) {
        catalog_with_answers(preview, confirmation, None, &[])
    }

    fn catalog_with_answers(
        preview: pb::SupersedeTailResponse,
        confirmation: Option<&str>,
        restored: Option<&str>,
        originals: &[&str],
    ) -> (ExitCode, String, String, Vec<pb::SupersedeTailRequest>) {
        catalog_with_reply(preview, confirmation, restored, originals, None)
    }

    fn catalog_with_reply(
        preview: pb::SupersedeTailResponse,
        confirmation: Option<&str>,
        restored: Option<&str>,
        originals: &[&str],
        second: Option<pb::SupersedeTailResponse>,
    ) -> (ExitCode, String, String, Vec<pb::SupersedeTailRequest>) {
        let runtime = crate::daemon_runtime().unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (channel, task) = runtime.block_on(async {
            let (client, server) = tokio::io::duplex(65536);
            let task = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(pb::catalog_server::CatalogServer::new(TestCatalog {
                        requests: requests.clone(),
                        preview,
                        second,
                    }))
                    .serve_with_incoming(tokio_stream::iter([Ok::<_, std::io::Error>(server)])),
            );
            let client = std::sync::Arc::new(std::sync::Mutex::new(Some(client)));
            let channel = tonic::transport::Endpoint::from_static("http://in-memory")
                .connect_with_connector(tower::service_fn(move |_| {
                    let client = client.lock().unwrap().take().expect("one connection");
                    async { Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client)) }
                }))
                .await
                .unwrap();
            (channel, task)
        });
        let tape = uuid::Uuid::from_bytes([7; 16]);
        let args = TapeSupersedeArgs {
            tape_uuid: tape.to_string(),
            ack_tape_uuid: tape.to_string(),
            confirm_supersede: confirmation.map(str::to_owned),
            restored_state: restored.map(str::to_owned),
            original_held: originals.iter().map(|id| (*id).to_owned()).collect(),
            endpoint: "unused".into(),
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_connected(
            &args,
            tape,
            &runtime,
            pb::catalog_client::CatalogClient::new(channel),
            &mut std::io::empty(),
            &mut out,
            &mut err,
        );
        task.abort();
        let requests = requests.lock().unwrap().clone();
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            requests,
        )
    }

    #[test]
    fn plr2a2b_d1_inspection_without_confirmation() {
        let (code, out, err, requests) = catalog_exchange(inspection_preview(), None);
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].confirm_supersede, None);
        assert_eq!(requests[0].observed_tape_log_sequence, None);
        assert!(requests[0].expected_found.is_empty());
        assert_eq!(requests[0].tape_uuid, vec![7; 16]);
        assert_eq!(requests[0].ack_tape_uuid, vec![7; 16]);
        assert_eq!(out, "Tape 07070707-0707-0707-0707-070707070707: inspection only; this command wrote nothing to the tape and discarded nothing.\n\
Site: open-scan.\n\
Committed boundary: partition 2, block 100.\n\
Suffix read: started at block 100; READ failed at block 102; blocks read successfully from the start: 2; sense 03/14/00.\n\
Failed READ: bytes accounted 524288; bytes the host reported transferred unknown.\n\
Head observed: object header.\n\
Files the tape log names after the boundary (from the log, not read from the tape): none.\n\
Whether a filemark or end-of-data mark follows the boundary was not measured.\n");
        assert_eq!(
            err,
            "Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.\nerror: inspection only: this build cannot discard this tail; this command changed nothing on the tape\n"
        );
        assert!(!out.contains("Tail to discard") && !err.contains("Tail to discard"));
    }

    #[test]
    fn plr2a2b_d2_inspection_refuses_empty_confirmation() {
        let mut preview = inspection_preview();
        let inspection = preview.inspection.as_mut().unwrap();
        inspection.read_sense.clear();
        inspection.accounted_bytes = None;
        inspection.host_bytes = Some(0);
        inspection.named_files = vec!["first".into(), "second".into()];
        let (code, out, err, requests) = catalog_exchange(preview, Some(""));
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].confirm_supersede, None);
        assert_eq!(err, "Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.\nerror: SupersedeInspectionOnly: --confirm-supersede cannot discard a torn tail in this build\n");
        assert_eq!(out, "Tape 07070707-0707-0707-0707-070707070707: inspection only; this command wrote nothing to the tape and discarded nothing.\n\
Site: open-scan.\n\
Committed boundary: partition 2, block 100.\n\
Suffix read: started at block 100; READ failed at block 102; blocks read successfully from the start: 2; sense none.\n\
Failed READ: bytes accounted unknown; bytes the host reported transferred 0.\n\
Head observed: object header.\n\
Files the tape log names after the boundary (from the log, not read from the tape): first, second.\n\
Whether a filemark or end-of-data mark follows the boundary was not measured.\n");
        assert!(!out.contains("Tail to discard") && !err.contains("Tail to discard"));
    }

    #[test]
    fn plr2a2b_d3_ordinary_tail_still_confirms() {
        let (code, out, err, requests) = catalog_exchange(
            pb::SupersedeTailResponse {
                found: vec!["object-id".into()],
                required_confirmation: "SUPERSEDE LABEL".into(),
                tape_log_sequence: 42,
                ..Default::default()
            },
            Some("SUPERSEDE LABEL"),
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].confirm_supersede, None);
        assert_eq!(
            requests[1].confirm_supersede.as_deref(),
            Some("SUPERSEDE LABEL")
        );
        assert_eq!(requests[1].observed_tape_log_sequence, Some(42));
        assert_eq!(requests[1].expected_found, vec!["object-id"]);
        assert_eq!(
            out,
            "Tape 07070707-0707-0707-0707-070707070707 tail superseded; append is available.\n"
        );
        assert_eq!(err, "Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.\nTail to discard: object-id\n");
    }

    /// Assert the complete output including newlines, unknowns, and both copy verdicts.
    #[test]
    fn plr2i_s1_rendered_inspections() {
        use crate::torn_tail_inspection::{inspection_json, render};
        use pb::{SupersedePath as Path, TornTailCondition as Condition, TornTailShape as Shape};
        let mut i = inspection_preview().inspection.unwrap();
        let show = |i: &pb::TornTailInspection| render("TEST", &inspection_json(i));
        let legacy = inspection_json(&i);
        assert_eq!(legacy["shape"], "unspecified");
        assert_eq!(legacy["path"], "unspecified");
        assert!(legacy["stretch"].is_null());
        assert_eq!(show(&i),"Tape TEST: inspection only; this command wrote nothing to the tape and discarded nothing.\n\
Site: open-scan.\n\
Committed boundary: partition 2, block 100.\n\
Suffix read: started at block 100; READ failed at block 102; blocks read successfully from the start: 2; sense 03/14/00.\n\
Failed READ: bytes accounted 524288; bytes the host reported transferred unknown.\n\
Head observed: object header.\n\
Files the tape log names after the boundary (from the log, not read from the tape): none.\n\
Whether a filemark or end-of-data mark follows the boundary was not measured.\n");
        i.site = "inspection".into();
        i.failing_lba = 100;
        i.path = Path::Repair as i32;
        i.stretch = Some(pb::TornTailStretch {
            first_position: Some(80),
            position_count: Some(20),
            files: [
                ("parity_map file 1", Condition::Parity, None, None),
                (
                    "object saved",
                    Condition::CopyElsewhere,
                    Some("copy\r\u{2028}A"),
                    Some("time\t\u{2029}Z"),
                ),
                ("object other", Condition::CopyElsewhere, Some("B"), None),
                ("object unnamed", Condition::CopyElsewhere, None, None),
                (
                    "object left\nmiddle\u{2028}right",
                    Condition::StatementNeeded,
                    None,
                    None,
                ),
                (
                    "tape_index_replica file 6",
                    Condition::NotCovered,
                    None,
                    None,
                ),
            ]
            .into_iter()
            .map(|(name, condition, tape, time)| pb::TornTailStretchFile {
                name: name.into(),
                condition: condition as i32,
                copy_tape: tape.map(str::to_owned),
                copy_verified_at: time.map(str::to_owned),
            })
            .collect(),
        });
        let value = inspection_json(&i);
        let files = &value["stretch"]["files"];
        assert_eq!(files[1]["copy_tape"], "copy\r\u{2028}A");
        assert_eq!(files[1]["copy_verified_at"], "time\t\u{2029}Z");
        assert_eq!(files[4]["name"], "object left\nmiddle\u{2028}right");
        assert_eq!(
            files[3],
            serde_json::json!({"name":"object unnamed","condition":"copy_elsewhere","copy_tape":null,"copy_verified_at":null})
        );
        let measured = "One SPACE probed for the closing filemark and crossed none.";
        let unmeasured =
            "Whether a filemark or end-of-data mark follows the boundary was not measured.";
        for (shape, key, blocks, bytes, head, read, description, last) in [
            (
                Shape::TornFile,
                "torn_file",
                1,
                262144,
                "object lost",
                "read a whole block",
                "a torn file at the boundary",
                measured,
            ),
            (
                Shape::TornFile,
                "torn_file",
                0,
                91484,
                "unrecognised",
                "failed after accounting for 91484 bytes",
                "a torn file at the boundary",
                measured,
            ),
            (
                Shape::CloseoutSidecar,
                "closeout_sidecar",
                1,
                262144,
                "parity-sidecar",
                "read a whole block",
                "an interrupted parity closeout sidecar at the boundary",
                measured,
            ),
            (
                Shape::NothingReadable,
                "nothing_readable",
                0,
                0,
                "unknown",
                "read nothing",
                "nothing readable at the boundary",
                unmeasured,
            ),
        ] {
            i.shape = shape as i32;
            i.blocks_read = blocks;
            i.accounted_bytes = Some(bytes);
            i.host_bytes = Some(bytes);
            i.head = head.into();
            i.read_sense = if blocks == 1 {
                String::new()
            } else {
                "03/11/00".into()
            };
            let sense = if blocks == 1 { "none" } else { "03/11/00" };
            assert_eq!(inspection_json(&i)["shape"], key);
            assert_eq!(show(&i),format!("Tape TEST: inspection only; this command wrote nothing to the tape and discarded nothing.
Site: inspection.
Committed boundary: partition 2, block 100.
Read at the boundary: one READ at block 100 {read}; sense {sense}.
That READ: bytes accounted {bytes}; bytes the host reported transferred {bytes}.
Head observed: {head}.
Files the tape log names after the boundary (from the log, not read from the tape): none.
Shape: {description}.
Saved stretch before the boundary: 20 positions from block 80, all read back.
Files with data in the stretch:
  parity_map file 1: parity data; needs no other copy.
  object \"saved\": another copy on tape copy??A, latest verification complete at time??Z.
  object \"other\": another copy on tape B, latest verification not recorded as complete.
  object \"unnamed\": another copy on tape unknown, latest verification not recorded as complete.
  object \"left\\u{{a}}middle\\u{{2028}}right\": no copy on another tape that a repair may rely on; a repair would need your statement about it.
  tape_index_replica file 6: not covered by a repair in this build.
Path a repair would take: repair.
{last}
C is the committed boundary at block 100. The repair will record the end of data again after the filemark at C−1, discarding everything from C onwards.
If an orchestrator wrote this tape, the repair runs on your statement only.
Looking after C on each call, a READ and a SPACE can each take up to 3,600 s. Reload time is unmeasured.
The repair also rewinds and locates the tape several times, 30-77 s each, measured near BOT on one drive.
The final SPACE to end of data can take up to 3,600 s. Allow several hours and do not interrupt the command.\n"));
        }
        i.shape = 99;
        i.path = 99;
        i.stretch = None;
        i.accounted_bytes = None;
        i.host_bytes = None;
        let unknown = inspection_json(&i);
        assert_eq!(unknown["shape"], "unknown");
        assert_eq!(unknown["path"], "unknown");
        let prefix="Tape TEST: inspection only; this command wrote nothing to the tape and discarded nothing.
Site: inspection.
Committed boundary: partition 2, block 100.
Read at the boundary: one READ at block 100 read nothing; sense 03/11/00.
That READ: bytes accounted unknown; bytes the host reported transferred unknown.
Head observed: unknown.
Files the tape log names after the boundary (from the log, not read from the tape): none.
Shape: not classified.";
        assert_eq!(show(&i),format!("{prefix}\nSaved stretch before the boundary: not reported.\nFiles with data in the stretch: not reported.\nPath a repair would take: not stated.\n{unmeasured}\n"));
        i.path = Path::Completion as i32;
        i.stretch = Some(pb::TornTailStretch::default());
        let empty=format!("{prefix}\nSaved stretch before the boundary: unknown positions from block unknown, all read back.");
        assert_eq!(show(&i),format!("{empty}\nFiles with data in the stretch: none.\nPath a repair would take: completion.\n{unmeasured}\n"));
        i.path = Path::WholeEnd as i32;
        i.stretch
            .as_mut()
            .unwrap()
            .files
            .push(pb::TornTailStretchFile {
                name: "other".into(),
                condition: 99,
                ..Default::default()
            });
        assert_eq!(
            inspection_json(&i)["stretch"]["files"][0]["condition"],
            "unknown"
        );
        assert_eq!(show(&i),format!("{empty}\nFiles with data in the stretch:\n  other: condition not reported.\nPath a repair would take: whole end.\n{unmeasured}\n"));
    }

    #[test]
    fn plr2bw_a7_daemon_exchange() {
        use crate::torn_tail_inspection::inspection_json;
        use pb::supersede_native_reference::SupersedePreviewBinding;
        let mut preview = inspection_preview();
        preview.required_confirmation = "SUPERSEDE LABEL".into();
        let inspection = preview.inspection.as_mut().unwrap();
        assert_eq!(
            inspection_json(inspection)["native_reference"],
            serde_json::Value::Null
        );
        inspection.native_reference = Some(pb::SupersedeNativeReference {
            binding: Some(SupersedePreviewBinding::default()),
            ..Default::default()
        });
        assert_eq!(
            inspection_json(inspection)["native_reference"],
            serde_json::json!({
                "sequence":null,"record_digest":null,"binding":{"session_id":null,"cursor_partition":null,"cursor_lba":null}
            })
        );
        let reference = pb::SupersedeNativeReference {
            sequence: Some(41),
            record_digest: Some(vec![0xab; 32]),
            binding: Some(SupersedePreviewBinding {
                session_id: Some(vec![0xcd; 16]),
                cursor_partition: Some(0),
                cursor_lba: Some(100),
            }),
        };
        inspection.native_reference = Some(reference.clone());
        inspection.site = "inspection".into();
        inspection.cursor_partition = 0;
        inspection.failing_lba = 100;
        inspection.blocks_read = 1;
        inspection.path = pb::SupersedePath::Repair as i32;
        inspection.shape = pb::TornTailShape::TornFile as i32;
        inspection.stretch = Some(pb::TornTailStretch {
            first_position: Some(98),
            position_count: Some(2),
            files: ["object retained", "object second"]
                .map(|name| pb::TornTailStretchFile {
                    name: name.into(),
                    condition: pb::TornTailCondition::StatementNeeded as i32,
                    ..Default::default()
                })
                .to_vec(),
        });
        let phrase = Some("SUPERSEDE LABEL");
        let ids = ["retained", "second"];
        let (code, out, err, requests) =
            catalog_with_answers(preview.clone(), phrase, Some("no"), &ids);
        assert_eq!(requests.len(), 2);
        let empty = pb::SupersedeTailRequest {
            tape_uuid: vec![7; 16],
            ack_tape_uuid: vec![7; 16],
            ..Default::default()
        };
        assert_eq!(requests[0], empty);
        assert_eq!(
            requests[1],
            pb::SupersedeTailRequest {
                confirm_supersede: Some("SUPERSEDE LABEL".into()),
                observed_tape_log_sequence: Some(41),
                expected_found: vec![],
                repair: Some(pb::SupersedeRepairConfirmation {
                    preview_reference: Some(reference),
                    path: pb::SupersedePath::Repair as i32,
                    shape: pb::TornTailShape::TornFile as i32,
                    restored_state: pb::RestoredStateAnswer::NotRestored as i32,
                    originals_held: vec!["retained".into(), "second".into()]
                }),
                ..empty
            }
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.contains("  object \"retained\": no copy on another tape"));
        assert!(out.contains("C is the committed boundary at block 100. The repair will record the end of data again after the filemark at C−1, discarding everything from C onwards.
If an orchestrator wrote this tape, the repair runs on your statement only.
Looking after C on each call, a READ and a SPACE can each take up to 3,600 s. Reload time is unmeasured.
The repair also rewinds and locates the tape several times, 30-77 s each, measured near BOT on one drive.
The final SPACE to end of data can take up to 3,600 s. Allow several hours and do not interrupt the command."));
        assert!(err.starts_with("Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.\nLooking after C on each call, a READ and a SPACE can each take up to 3,600 s. Reload time is unmeasured.
The repair also rewinds and locates the tape several times, 30-77 s each, measured near BOT on one drive.
The final SPACE to end of data can take up to 3,600 s. Allow several hours and do not interrupt the command.\nerror: "),"{err}");
        assert!(err.contains("TornTailRepairFailed:"));
        for (answer, originals, missing) in [
            (None, &ids[..], "--restored-state"),
            (
                Some("no"),
                &["object retained", "second"][..],
                "--original-held \"retained\"",
            ),
            (Some("no"), &["retained"][..], "--original-held \"second\""),
        ] {
            let (code, _, err, requests) =
                catalog_with_answers(preview.clone(), phrase, answer, originals);
            assert_eq!(requests.len(), 1);
            assert_eq!(code, ExitCode::FAILURE);
            assert!(
                err.contains("inspection only: nothing was written; ") && err.contains(missing),
                "{err}"
            );
        }
        preview
            .inspection
            .as_mut()
            .unwrap()
            .stretch
            .as_mut()
            .unwrap()
            .files[0]
            .name = "object file 1".into();
        let (_, _, err, requests) =
            catalog_with_answers(preview, phrase, Some("no"), &["file 1", "second"]);
        assert_eq!(requests.len(), 1);
        assert!(err.contains("no object id"), "{err}");
    }

    #[test]
    fn plr2bw_a10_daemon_and_json_read_counts() {
        for n in [262144, 91484] {
            let mut preview = inspection_preview();
            let i = preview.inspection.as_mut().unwrap();
            i.site = "inspection".into();
            i.blocks_read = 0;
            i.failing_lba = i.cursor_lba;
            i.accounted_bytes = Some(n);
            i.host_bytes = Some(n);
            i.read_sense = "03/11/00".into();
            i.path = pb::SupersedePath::Repair as i32;
            i.shape = pb::TornTailShape::TornFile as i32;
            let json = crate::torn_tail_inspection::inspection_json(i);
            let standalone = crate::torn_tail_inspection::render("TEST", &json);
            let (_, daemon, _, requests) = catalog_exchange(preview, None);
            assert_eq!(requests.len(), 1);
            for rendered in [daemon, standalone] {
                assert!(
                    rendered.contains(&format!(
                        "READ at block 100 failed after accounting for {n} bytes; sense 03/11/00."
                    )),
                    "{rendered}"
                );
                assert!(rendered
                    .contains("One SPACE probed for the closing filemark and crossed none."));
                assert!(
                    !rendered.contains("part of a block") && !rendered.contains("After that block")
                );
            }
        }
    }
    /// A valid A7 confirmation must expose the completed response's exact shape and errors.
    #[test]
    fn plr2bw_3fr1_completed_repair() {
        use pb::supersede_native_reference::SupersedePreviewBinding;
        use pb::{SupersedePath, TornTailShape as Shape};
        let mut preview = inspection_preview();
        preview.required_confirmation = "SUPERSEDE LABEL".into();
        let i = preview.inspection.as_mut().unwrap();
        i.site = "inspection".into();
        i.shape = Shape::TornFile as i32;
        i.path = SupersedePath::Repair as i32;
        i.native_reference = Some(pb::SupersedeNativeReference {
            sequence: Some(41),
            record_digest: Some(vec![0xab; 32]),
            binding: Some(SupersedePreviewBinding {
                session_id: Some(vec![0xcd; 16]),
                cursor_partition: Some(2),
                cursor_lba: Some(100),
            }),
        });
        i.stretch = Some(pb::TornTailStretch::default());
        let tape = uuid::Uuid::from_bytes([7; 16]).to_string();
        let rendered = crate::torn_tail_inspection::render(
            &tape,
            &crate::torn_tail_inspection::inspection_json(i),
        );
        for (shape, suffix) in [
            (Some(Shape::TornFile), "Tape tail repaired. Append is available."),
            (Some(Shape::NothingReadable), "Tape tail repaired. Append is available. The shape changed from a torn file to nothing readable at the boundary."),
            (None, ""),
        ] {
            let mut completed = preview.clone();
            completed.completed = true;
            if let Some(shape) = shape { completed.inspection.as_mut().unwrap().shape = shape as i32; }
            else { completed.inspection = None; }
            let (code, out, err, requests) = catalog_with_reply(preview.clone(), Some("SUPERSEDE LABEL"), Some("no"), &[], Some(completed));
            assert_eq!(requests.len(), 2);
            assert!(requests[1].repair.is_some());
            if shape.is_some() {
                assert_eq!(code, ExitCode::SUCCESS, "{err}");
                assert_eq!(out, format!("{rendered}Tape {tape}. {suffix}\n"));
                assert!(!err.contains("error:"), "{err}");
            } else {
                assert_eq!(code, ExitCode::FAILURE);
                assert_eq!(out, rendered);
                assert!(err.ends_with("error: daemon did not return the repair inspection\n"), "{err}");
            }
        }
    }
    #[test]
    fn plr2br_t8_daemon_reruns() {
        use pb::SupersedePath::{Completion, Repair, WholeEnd};
        let phrase = Some("SUPERSEDE LABEL");
        for (path, route) in [
            (Completion, "completion"),
            (WholeEnd, "whole-end"),
            (Repair, "repair from step 5"),
        ] {
            let mut preview = inspection_preview();
            preview.required_confirmation = "SUPERSEDE LABEL".into();
            let i = preview.inspection.as_mut().unwrap();
            i.rerun = Some(true);
            i.site = "inspection".into();
            i.path = path as i32;
            i.native_reference = Some(pb::SupersedeNativeReference {
                sequence: Some(41),
                record_digest: Some(vec![0xab; 32]),
                binding: Some(pb::supersede_native_reference::SupersedePreviewBinding {
                    session_id: Some(vec![0xcd; 16]),
                    cursor_partition: Some(2),
                    cursor_lba: Some(100),
                }),
            });
            i.stretch = Some(pb::TornTailStretch {
                first_position: Some(98),
                position_count: Some(2),
                files: vec![pb::TornTailStretchFile {
                    name: "object saved".into(),
                    condition: pb::TornTailCondition::StatementNeeded as i32,
                    copy_tape: None,
                    copy_verified_at: None,
                }],
            });
            if path == Repair {
                i.shape = pb::TornTailShape::TornFile as i32;
            } else {
                i.blocks_read = 0;
                i.failing_lba = 100;
                i.head = "unknown".into();
                i.read_sense = "08/00/05".into();
                i.accounted_bytes = Some(0);
                i.host_bytes = Some(0);
            }
            let mut second = preview.clone();
            second.completed = true;
            if path == WholeEnd {
                second.inspection = None;
            }
            let whole = path == WholeEnd;
            let mut cases = vec![(None, None, &[][..], Some("--confirm-supersede"))];
            if !whole {
                cases.extend([
                    (phrase, None, &[][..], Some("--restored-state")),
                    (
                        phrase,
                        Some("no"),
                        &[][..],
                        Some("--original-held \"saved\""),
                    ),
                ]);
            }
            cases.push((
                phrase,
                (!whole).then_some("no"),
                if whole { &[][..] } else { &["saved"][..] },
                None,
            ));
            for (answer, state, ids, decline) in cases {
                let (code, out, err, requests) =
                    catalog_with_reply(preview.clone(), answer, state, ids, Some(second.clone()));
                assert_eq!(out.matches("inspection only;").count(), 1, "{out}");
                assert!(
                    out.contains(&format!(
                        "This is a rerun of an interrupted repair. It will take the {route} path."
                    )),
                    "{out}"
                );
                if path != Repair {
                    assert!(
                        out.contains("The READ measured end of data at the committed boundary.")
                    );
                    for stream in [&out, &err] {
                        for false_claim in [
                            "was not measured",
                            "SPACE probed",
                            "Reload time",
                            "30-77 s",
                            "final SPACE",
                        ] {
                            assert!(!stream.contains(false_claim), "{stream}");
                        }
                    }
                }
                if let Some(reason) = decline {
                    assert_eq!(requests.len(), 1);
                    assert_eq!(code, ExitCode::FAILURE);
                    assert!(err.contains(reason), "{err}");
                    continue;
                }
                assert_eq!(requests.len(), 2);
                let binding = requests[1].repair.as_ref().unwrap();
                let i = preview.inspection.as_ref().unwrap();
                assert_eq!(binding.preview_reference, i.native_reference);
                assert_eq!((binding.path, binding.shape), (i.path, i.shape));
                assert_eq!(
                    binding.restored_state,
                    if whole {
                        0
                    } else {
                        pb::RestoredStateAnswer::NotRestored as i32
                    }
                );
                assert_eq!(binding.originals_held, ids);
                assert_eq!(requests[1].confirm_supersede.as_deref(), phrase);
                let success = if whole {
                    "tail superseded"
                } else {
                    "tail repaired"
                };
                assert_eq!(
                    out.matches(success).count(),
                    1,
                    "missing {success}: {out} {err}"
                );
                assert_eq!(code, ExitCode::SUCCESS, "{err}");
            }
        }
    }
}
