//! gRPC implementations for daemon control and catalog discovery.

use std::pin::Pin;

use tokio_stream::Stream;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::api_state::ApiState;
use crate::auth::{authorize_request, AuthPermission};
use crate::catalog_conversion::{
    audit_actor_fingerprint, blocking_status, catalog_unit_filter, catalog_unit_stream,
    catalog_unit_to_proto, decode_object_id, decode_required_idempotency, decode_text_id,
    decode_uuid_bytes, find_copy_object_for_key, find_object_for_key, list_entries_for_unit,
    manual_finalize_request_fingerprint, native_object_file_to_proto, native_object_stream,
    object_copy_to_proto, object_record_to_proto, operation_to_proto,
    reject_unimplemented_idempotency, tape_file_to_proto, tape_finalization_to_proto,
    tape_pool_to_proto, tape_to_proto, tape_to_proto_with_rollups,
};
use crate::catalog_request::{
    ensure_enumerate_objects_scope_is_all, ensure_enumerate_units_scope_is_all, ensure_unpaged,
};
use crate::pb;
use crate::startup_media_readiness::status_from_state_error;

type TapeInventoryItemStream =
    Pin<Box<dyn Stream<Item = Result<pb::TapeInventoryStreamItem, Status>> + Send + 'static>>;

/// Implementation of the process-level Daemon service.
#[derive(Clone)]
pub struct DaemonService {
    pub(crate) state: ApiState,
}

#[tonic::async_trait]
impl pb::daemon_server::Daemon for DaemonService {
    async fn health(&self, request: Request<()>) -> Result<Response<pb::HealthResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let quick_check = self
            .state
            .index()?
            .quick_check()
            .map_err(|err| Status::internal(err.to_string()))?;
        let authority_health = self.state.library_authority_health();
        let motion_fenced = authority_health
            .as_ref()
            .is_some_and(|health| health.status == pb::component_health::Status::ReadOnly as i32);
        let status = if motion_fenced {
            pb::health_response::Status::ReadOnly
        } else if quick_check == "ok" {
            pb::health_response::Status::Healthy
        } else {
            pb::health_response::Status::Degraded
        };
        let mut components = std::collections::HashMap::new();
        components.insert("sqlite_index".to_string(), quick_check.clone());
        let component_status = if quick_check == "ok" {
            pb::component_health::Status::Healthy
        } else {
            pb::component_health::Status::Other
        };
        let mut component_health = vec![pb::ComponentHealth {
            component: "sqlite_index".to_string(),
            status: component_status as i32,
            other_status: if component_status == pb::component_health::Status::Other {
                quick_check.clone()
            } else {
                String::new()
            },
        }];
        if let Some(health) = authority_health {
            components.insert(
                "library_authority".into(),
                if motion_fenced {
                    "motion_fenced"
                } else {
                    "healthy"
                }
                .into(),
            );
            component_health.push(health);
        }
        let fences = self
            .state
            .index()?
            .list_active_tape_io_fences()
            .map_err(status_from_state_error)?;
        Ok(Response::new(pb::HealthResponse {
            active_tape_io_fence_count: fences.len() as u64,
            active_tape_io_fences: fences.into_iter().map(tape_io_fence_to_proto).collect(),
            status: status as i32,
            components,
            detail: if motion_fenced {
                format!("motion fenced after authority/projection/evidence failure; sqlite quick_check={quick_check}")
            } else {
                format!("sqlite quick_check={quick_check}")
            },
            component_health,
            supported_endpoint_kinds: vec!["library".into(), "standalone".into()],
            daemon_capabilities: self.state.daemon_capabilities(),
            observed_endpoints: self.state.observed_endpoints(),
        }))
    }

    async fn version(&self, request: Request<()>) -> Result<Response<pb::VersionResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        Ok(Response::new(pb::VersionResponse {
            daemon_version: self.state.daemon_version.clone(),
            api_version: self.state.api_version.clone(),
            rust_target: self.state.rust_target.clone(),
            supported_endpoint_kinds: vec!["library".into(), "standalone".into()],
            daemon_capabilities: self.state.daemon_capabilities(),
            observed_endpoints: self.state.observed_endpoints(),
        }))
    }

    async fn get_operation(
        &self,
        request: Request<pb::GetOperationRequest>,
    ) -> Result<Response<pb::OperationStatus>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let operation_uuid =
            decode_uuid_bytes(request.into_inner().operation_id.as_slice(), "operation_id")?;
        let operation_id = Uuid::from_bytes(operation_uuid).to_string();
        let operation = self
            .state
            .index()?
            .get_operation(operation_id.as_str())
            .map_err(|err| Status::internal(err.to_string()))?
            .ok_or_else(|| Status::not_found("operation not found"))?;
        Ok(Response::new(overlay_operation(
            &self.state,
            operation_to_proto(operation)?,
        )))
    }

    async fn list_operations(
        &self,
        request: Request<pb::ListOperationsRequest>,
    ) -> Result<Response<pb::ListOperationsResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_unpaged(request.page_token.as_ref(), request.page_size)?;
        let operations = self
            .state
            .index()?
            .list_operations()
            .map_err(|err| Status::internal(err.to_string()))?
            .into_iter()
            .map(|record| {
                let started = record.started_at_utc.clone();
                let stored_state = record.state.clone();
                let status = overlay_operation(&self.state, operation_to_proto(record)?);
                let state = if status.state
                    == crate::catalog_conversion::operation_state(&stored_state) as i32
                {
                    stored_state
                } else {
                    match pb::OperationState::try_from(status.state) {
                        Ok(pb::OperationState::Queued) => "queued",
                        Ok(pb::OperationState::Running) => "running",
                        Ok(pb::OperationState::Succeeded) => "finished",
                        Ok(pb::OperationState::Failed) => "failed",
                        Ok(pb::OperationState::Cancelled) => "cancelled_before_dispatch",
                        Ok(pb::OperationState::CompletionUnknown) => "completion_unknown",
                        _ => "unspecified",
                    }
                    .to_owned()
                };
                Ok::<_, Status>((status, state, started))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let operations = operations
            .into_iter()
            .filter_map(|(status, state, started)| {
                crate::operations::matches_filter(
                    &status.operation_kind,
                    &state,
                    &started,
                    &request.filter,
                )
                .then_some(status)
            })
            .collect();
        Ok(Response::new(pb::ListOperationsResponse {
            operations,
            next_page_token: None,
        }))
    }

    async fn cancel_operation(
        &self,
        request: Request<pb::CancelOperationRequest>,
    ) -> Result<Response<pb::CancelOperationResponse>, Status> {
        let actor = authorize_request(&request, AuthPermission::OperationControl)?;
        let request = request.into_inner();
        reject_unimplemented_idempotency(request.idempotency_key.as_ref(), "CancelOperation")?;
        let operation_uuid = decode_uuid_bytes(request.operation_id.as_slice(), "operation_id")?;
        let operation_id = Uuid::from_bytes(operation_uuid);
        if let Some(runtime) = self.state.catalog.library_runtime() {
            let head = match runtime.reject_accepted_manual_cancel(operation_uuid, actor.clone()) {
                Ok(head) => head,
                Err(error) => {
                    if self
                        .state
                        .operations
                        .kind_of(&operation_id)
                        .is_some_and(|kind| kind != "finalize_tape")
                    {
                        None
                    } else {
                        return Err(Status::failed_precondition(error.to_string()));
                    }
                }
            };
            if let Some(head) = head {
                use remanence_state::library_log::OperationEvent;
                let resulting_state = match head {
                    OperationEvent::Finished(_) | OperationEvent::CompletedAfterCancel(_) => {
                        pb::OperationState::Succeeded
                    }
                    OperationEvent::Failed(_) => pb::OperationState::Failed,
                    OperationEvent::CancelledBeforeDispatch(_) => pb::OperationState::Cancelled,
                    OperationEvent::CompletionUnknown(_) => pb::OperationState::CompletionUnknown,
                    OperationEvent::Accepted(_)
                    | OperationEvent::Started(_)
                    | OperationEvent::CancelRequested(_)
                    | OperationEvent::CancellationRejected(_) => pb::OperationState::Running,
                };
                return Ok(Response::new(pb::CancelOperationResponse {
                    resulting_state: resulting_state as i32,
                    detail: if resulting_state == pb::OperationState::Running {
                        "an accepted finalization cannot be cancelled; it completes when a drive is ready"
                    } else {
                        "operation is already terminal"
                    }.into(),
                }));
            }
        }
        let resulting_state = self.state.operations.request_cancel(&operation_id)?;
        if matches!(
            resulting_state,
            pb::OperationState::Succeeded
                | pb::OperationState::Failed
                | pb::OperationState::Cancelled
                | pb::OperationState::CompletionUnknown
        ) {
            return Ok(Response::new(pb::CancelOperationResponse {
                resulting_state: resulting_state as i32,
                detail: "operation is already terminal".to_string(),
            }));
        }
        let operation_kind = self
            .state
            .operations
            .kind_of(&operation_id)
            .ok_or_else(|| Status::not_found("operation not found"))?;
        // `request.force` is not recorded: the typed CancelRequested record has no force.
        self.state
            .record_cancel_requested(actor, operation_id, &operation_kind)?;
        Ok(Response::new(pb::CancelOperationResponse {
            resulting_state: resulting_state as i32,
            detail: "cancellation requested".to_string(),
        }))
    }

    type WatchOperationStream = crate::operations::OperationStatusStream;

    async fn watch_operation(
        &self,
        request: Request<pb::GetOperationRequest>,
    ) -> Result<Response<Self::WatchOperationStream>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let operation_uuid =
            decode_uuid_bytes(request.into_inner().operation_id.as_slice(), "operation_id")?;
        let stream = self
            .state
            .operations
            .watch(&Uuid::from_bytes(operation_uuid))?;
        Ok(Response::new(stream))
    }
}

/// Implementation of the read-only Catalog service skeleton.
#[derive(Clone)]
pub struct CatalogService {
    pub(crate) state: ApiState,
}

#[tonic::async_trait]
impl pb::catalog_server::Catalog for CatalogService {
    async fn list_tapes(
        &self,
        request: Request<pb::ListTapesRequest>,
    ) -> Result<Response<pb::ListTapesResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        if !request.library_uuid.is_empty() {
            return Err(Status::unimplemented(
                "library-scoped tape listing is not wired in this slice",
            ));
        }
        ensure_unpaged(request.page_token.as_ref(), request.page_size)?;
        let pool_id = request.pool_id.trim();
        let pool_id = if pool_id.is_empty() {
            None
        } else {
            Some(pool_id)
        };
        let kind = match request.kind.trim() {
            "" | "data" => remanence_state::TapeKindFilter::Data,
            "cleaning" => remanence_state::TapeKindFilter::Cleaning,
            "all" => remanence_state::TapeKindFilter::All,
            other => {
                return Err(Status::invalid_argument(format!(
                    "ListTapes kind must be empty, data, cleaning, or all, got {other:?}"
                )));
            }
        };
        let tapes = self
            .state
            .index()?
            .list_tapes(pool_id, kind)
            .map_err(status_from_state_error)?
            .into_iter()
            .collect::<Vec<_>>();
        let state = self.state.clone();
        let tapes = tokio::task::spawn_blocking(move || {
            tapes
                .into_iter()
                .map(|tape| state.tape_with_debt_or_error(tape_to_proto(tape)))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| Status::internal(format!("tape debt task: {e}")))?;
        let fences = self
            .state
            .index()?
            .list_active_tape_io_fences()
            .map_err(status_from_state_error)?;
        Ok(Response::new(pb::ListTapesResponse {
            active_tape_io_fence_count: fences.len() as u64,
            active_tape_io_fences: fences.into_iter().map(tape_io_fence_to_proto).collect(),
            tapes,
            next_page_token: None,
        }))
    }

    async fn list_tape_pools(
        &self,
        request: Request<pb::ListTapePoolsRequest>,
    ) -> Result<Response<pb::ListTapePoolsResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_unpaged(request.page_token.as_ref(), request.page_size)?;
        let pools = self
            .state
            .index()?
            .list_tape_pools()
            .map_err(|err| Status::internal(err.to_string()))?
            .into_iter()
            .map(tape_pool_to_proto)
            .collect::<Vec<_>>();
        Ok(Response::new(pb::ListTapePoolsResponse {
            pools,
            next_page_token: None,
        }))
    }

    async fn get_tape_pool(
        &self,
        request: Request<pb::GetTapePoolRequest>,
    ) -> Result<Response<pb::TapePool>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        let pool_id = request.pool_id.trim();
        if pool_id.is_empty() {
            return Err(Status::invalid_argument("pool_id must not be empty"));
        }
        let pool = self
            .state
            .index()?
            .get_tape_pool(pool_id)
            .map_err(status_from_state_error)?
            .ok_or_else(|| Status::not_found("tape pool not found"))?;
        Ok(Response::new(tape_pool_to_proto(pool)))
    }

    async fn get_tape(
        &self,
        request: Request<pb::GetTapeRequest>,
    ) -> Result<Response<pb::Tape>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        let tape_uuid = decode_uuid_bytes(request.tape_uuid.as_slice(), "tape_uuid")?;
        let state = self.state.clone();
        let tape = tokio::task::spawn_blocking(move || {
            let index = state.index()?;
            let tape = index
                .get_tape(&tape_uuid)
                .map_err(|err| Status::internal(err.to_string()))?
                .ok_or_else(|| Status::not_found("tape not found"))?;
            let rollups = index
                .tape_drive_correlation_rollups(&tape_uuid)
                .map_err(status_from_state_error)?;
            state.tape_with_debt(tape_to_proto_with_rollups(tape, rollups))
        })
        .await
        .map_err(|e| Status::internal(format!("tape debt task: {e}")))??;
        Ok(Response::new(tape))
    }

    type GetTapeInventoryStream = TapeInventoryItemStream;

    async fn get_tape_inventory(
        &self,
        request: Request<pb::TapeInventoryRequest>,
    ) -> Result<Response<Self::GetTapeInventoryStream>, Status> {
        authorize_request(&request, AuthPermission::ReadTape)?;
        let tape_uuid = decode_uuid_bytes(request.into_inner().tape_uuid.as_slice(), "tape_uuid")?;
        let inventory = crate::mount::tape_inventory(&self.state, tape_uuid).await?;
        Ok(Response::new(Box::pin(inventory)))
    }

    async fn start_tape_verification(
        &self,
        request: Request<pb::StartTapeVerificationRequest>,
    ) -> Result<Response<pb::OperationRef>, Status> {
        let actor = authorize_request(&request, AuthPermission::ReadTape)?;
        let tape_uuid = decode_uuid_bytes(&request.into_inner().tape_uuid, "tape_uuid")?;
        let (operation, _) = crate::tape_verification::start(
            &self.state,
            actor,
            tape_uuid,
            std::time::Duration::from_secs(
                crate::readiness_wait::DEFAULT_OPERATION_READY_WAIT_SECONDS,
            ),
        )?;
        Ok(Response::new(operation))
    }

    async fn get_tape_verification(
        &self,
        request: Request<pb::GetOperationRequest>,
    ) -> Result<Response<pb::TapeIndexVerification>, Status> {
        authorize_request(&request, AuthPermission::ReadTape)?;
        let id = Uuid::from_bytes(decode_uuid_bytes(
            &request.into_inner().operation_id,
            "operation_id",
        )?);
        Ok(Response::new(self.state.operations.verification(&id)?))
    }

    async fn verify_tape_index(
        &self,
        request: Request<pb::VerifyTapeIndexRequest>,
    ) -> Result<Response<pb::TapeIndexVerification>, Status> {
        let actor = authorize_request(&request, AuthPermission::ReadTape)?;
        let tape_uuid = decode_uuid_bytes(&request.into_inner().tape_uuid, "tape_uuid")?;
        let (_, result) = crate::tape_verification::start(
            &self.state,
            actor,
            tape_uuid,
            std::time::Duration::ZERO,
        )?;
        let result = result
            .await
            .map_err(|_| Status::unavailable("verification task stopped"))??;
        Ok(Response::new(result))
    }

    async fn list_tape_files(
        &self,
        request: Request<pb::ListTapeFilesRequest>,
    ) -> Result<Response<pb::ListTapeFilesResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_unpaged(request.page_token.as_ref(), request.page_size)?;
        let tape_uuid = decode_uuid_bytes(request.tape_uuid.as_slice(), "tape_uuid")?;
        let tape_files = self
            .state
            .index()?
            .list_tape_files(&tape_uuid)
            .map_err(|err| Status::internal(err.to_string()))?
            .into_iter()
            .map(tape_file_to_proto)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Response::new(pb::ListTapeFilesResponse {
            tape_files,
            next_page_token: None,
        }))
    }

    type EnumerateObjectsStream =
        Pin<Box<dyn Stream<Item = Result<pb::ObjectRecord, Status>> + Send + 'static>>;

    async fn enumerate_objects(
        &self,
        request: Request<pb::EnumerateObjectsRequest>,
    ) -> Result<Response<Self::EnumerateObjectsStream>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_enumerate_objects_scope_is_all(&request)?;
        if request.reconcile_from_tape {
            return Err(Status::unimplemented(
                "direct tape reconciliation is not wired in this slice",
            ));
        }
        Ok(Response::new(native_object_stream(self.state.index_path())))
    }

    async fn get_object(
        &self,
        request: Request<pb::GetObjectRequest>,
    ) -> Result<Response<pb::ObjectRecord>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        let object = find_object_for_key(&self.state, request.key, &request.pool_id)?
            .ok_or_else(|| Status::not_found("object not found"))?;
        Ok(Response::new(object_record_to_proto(object)?))
    }

    async fn find_object_copies(
        &self,
        request: Request<pb::FindObjectCopiesRequest>,
    ) -> Result<Response<pb::FindObjectCopiesResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        let object = find_copy_object_for_key(&self.state, request.key, &request.pool_id)?
            .ok_or_else(|| Status::not_found("object not found"))?;
        let copies = object
            .instances
            .iter()
            .map(object_copy_to_proto)
            .collect::<Vec<_>>();
        Ok(Response::new(pb::FindObjectCopiesResponse {
            object: Some(object_record_to_proto(object)?),
            copies,
        }))
    }

    async fn reconcile_tape(
        &self,
        request: Request<pb::ReconcileTapeRequest>,
    ) -> Result<Response<pb::OperationRef>, Status> {
        let actor = authorize_request(&request, AuthPermission::OperationControl)?;
        let request = request.into_inner();
        reject_unimplemented_idempotency(request.idempotency_key.as_ref(), "ReconcileTape")?;
        // The scan and its SQL replace of the tape's files and state are not recorded by the
        // library log. Refuse before anything is resolved, reserved, recorded or loaded.
        // The refusal names the tape the request names. Decoding it is pure; a request whose tape
        // does not decode answers its decode error and records nothing.
        if let Some(runtime) = self.state.catalog.library_runtime() {
            let tape_uuid = decode_uuid_bytes(request.tape_uuid.as_slice(), "tape_uuid")?;
            runtime.record_refusal(
                remanence_state::library_log::RefusalCode::ReconcileTapeDeferred,
                remanence_state::library_runtime::RefusalSubject::Tape(Some(tape_uuid)),
                actor,
            );
            return Err(Status::failed_precondition(
                "ReconcileTapeDeferred: reconciling a tape from a physical scan is deferred; no tape was loaded or scanned",
            ));
        }
        let tape_uuid = decode_uuid_bytes(request.tape_uuid.as_slice(), "tape_uuid")?;
        let pool = self.state.drive_pool()?.clone();
        let library_serial =
            crate::mount::resolve_tape_library_serial(&self.state, &pool, &tape_uuid)?;
        let changer = pool.changer_tx(&library_serial)?;
        pool.reserve_library_exclusive(&library_serial)?;
        use prost::Message;
        use sha2::Digest;
        let fingerprint = sha2::Sha256::digest(request.encode_to_vec()).into();
        let operation_id = match self.state.accept_owner_request(
            actor,
            "reconcile_tape",
            "tape",
            Uuid::from_bytes(tape_uuid).to_string(),
            fingerprint,
        ) {
            Ok(id) => id,
            Err(error) => {
                pool.release_library(&library_serial);
                return Err(error);
            }
        };
        pool.set_library_holder(&library_serial, "reconcile_tape", operation_id);
        let handle = self
            .state
            .operations
            .register(operation_id, "reconcile_tape");
        match changer.try_send(crate::write_owner::ChangerCommand::Reconcile {
            tape_uuid,
            handle: handle.clone(),
        }) {
            Ok(()) => Ok(Response::new(pb::OperationRef {
                operation_id: operation_id.as_bytes().to_vec(),
            })),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                let error = "drive-session owner is busy";
                pool.release_library(&library_serial);
                self.state
                    .record_operation_failed(operation_id, "reconcile_tape", error)?;
                handle.publish_failed(error, &[("phase", "dispatch")]);
                Err(Status::failed_precondition(error))
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                let error = "drive-session owner is stopped";
                pool.release_library(&library_serial);
                self.state
                    .record_operation_failed(operation_id, "reconcile_tape", error)?;
                handle.publish_failed(error, &[("phase", "dispatch")]);
                Err(Status::unavailable(error))
            }
        }
    }

    async fn closeout_tape(
        &self,
        request: Request<pb::CloseoutTapeRequest>,
    ) -> Result<Response<pb::OperationRef>, Status> {
        let actor = authorize_request(&request, AuthPermission::OperationControl)?;
        crate::tape_closeout::start(&self.state, actor, request.into_inner()).map(Response::new)
    }

    async fn supersede_tail(
        &self,
        request: Request<pb::SupersedeTailRequest>,
    ) -> Result<Response<pb::SupersedeTailResponse>, Status> {
        let actor = authorize_request(&request, AuthPermission::OperationControl)?;
        let request = request.into_inner();
        #[cfg(feature = "test-support")]
        crate::engine::drive_adapter::repair_fixture::record(&request);
        let uuid = decode_uuid_bytes(&request.tape_uuid, "tape_uuid")?;
        let ack = decode_uuid_bytes(&request.ack_tape_uuid, "ack_tape_uuid")?;
        if uuid != ack {
            return Err(Status::invalid_argument(
                "ack_tape_uuid must match tape_uuid",
            ));
        }
        crate::mount::supersede_tail(&self.state, request, actor)
            .await
            .map(Response::new)
    }

    #[allow(deprecated)]
    async fn finalize_tape(
        &self,
        request: Request<pb::FinalizeTapeRequest>,
    ) -> Result<Response<pb::TapeFinalization>, Status> {
        let actor = authorize_request(&request, AuthPermission::OperationControl)?;
        let request = request.into_inner();
        let tape_uuid = decode_uuid_bytes(request.tape_uuid.as_slice(), "tape_uuid")?;
        let expected_pool_id = request
            .expected_pool_id
            .map(|value| {
                if value.trim().is_empty() || value.trim() != value {
                    return Err(Status::invalid_argument(
                        "expected_pool_id must be non-empty canonical text without surrounding whitespace",
                    ));
                }
                Ok(value)
            })
            .transpose()?;
        if request.reason.trim().is_empty() {
            return Err(Status::invalid_argument(
                "reason must contain at least one non-whitespace character",
            ));
        }
        let idempotency_key =
            decode_required_idempotency(request.idempotency_key.as_ref(), "FinalizeTape")?;
        if idempotency_key.is_nil() {
            return Err(Status::invalid_argument(
                "FinalizeTape idempotency_key must not be the nil UUID",
            ));
        }
        let actor_fingerprint = audit_actor_fingerprint(&actor);
        let request_fingerprint = manual_finalize_request_fingerprint(
            tape_uuid,
            expected_pool_id.as_deref(),
            actor_fingerprint.as_str(),
            request.reason.as_bytes(),
        );
        let result = crate::mount::manual_finalize_tape(
            &self.state,
            crate::mount::ManualFinalizeTapeAdmission {
                candidate_operation_id: Uuid::new_v4(),
                actor,
                actor_fingerprint,
                idempotency_key,
                request_fingerprint,
                tape_uuid,
                expected_pool_id,
                reason: request.reason,
            },
        )
        .await?;
        let response = match result {
            crate::write_owner::ManualFinalizeTapeResult::Busy { operation_id } => pb::TapeFinalization {
                tape_uuid: tape_uuid.to_vec(),
                operation_id: None,
                progress: pb::TapeFinalizationProgress::Unspecified as i32,
                completed_replicas: None,
                replica_health: Vec::new(),
                replica_progress: Vec::new(),
                edition_digest: None,
                layout_digest: None,
                outcome: pb::TapeFinalizationOutcome::Busy as i32,
                trigger: "operator_close_out".to_string(),
                detail: operation_id.map_or_else(
                    || "tape has an in-flight owner; no state or media motion occurred".to_string(),
                    |id| format!("tape is finalizing; watch operation {id}; no state or media motion occurred"),
                ),
            },
            crate::write_owner::ManualFinalizeTapeResult::Accepted(reply) => {
                tape_finalization_to_proto(tape_uuid, Some(reply.operation_id), reply.projection)
            }
        };
        Ok(Response::new(response))
    }

    async fn get_tape_finalization(
        &self,
        request: Request<pb::GetTapeFinalizationRequest>,
    ) -> Result<Response<pb::TapeFinalization>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let tape_uuid = decode_uuid_bytes(request.into_inner().tape_uuid.as_slice(), "tape_uuid")?;
        let index = self.state.index()?;
        let tape = index
            .get_tape(&tape_uuid)
            .map_err(status_from_state_error)?
            .ok_or_else(|| Status::not_found("tape not found"))?;
        let projection = tape
            .terminal_finalization
            .ok_or_else(|| Status::not_found("tape has no terminal-finalization authority"))?;
        let operation_id = projection.operation_id;
        let mut response = tape_finalization_to_proto(tape_uuid, operation_id, projection);
        if response.outcome == pb::TapeFinalizationOutcome::Finalizing as i32
            || response.outcome == pb::TapeFinalizationOutcome::RecoveryRequired as i32
        {
            if let Some(id) = operation_id {
                if let Some(live) = self.state.operations.latest(&id).filter(|live| {
                    live.state == pb::OperationState::Failed as i32
                        || live.state == pb::OperationState::CompletionUnknown as i32
                }) {
                    response.detail = live.error_summary;
                } else if let Some(operation) = index
                    .get_operation(&id.to_string())
                    .map_err(status_from_state_error)?
                {
                    if let Some(summary) = operation.error_summary {
                        response.detail = summary;
                    } else if response.outcome
                        == pb::TapeFinalizationOutcome::RecoveryRequired as i32
                        && operation.state == "completion_unknown"
                    {
                        response.detail =
                            "finalization completion is unknown; the tape needs operator recovery"
                                .into();
                    }
                }
            }
        }
        Ok(Response::new(response))
    }

    async fn list_files_in_object(
        &self,
        request: Request<pb::ListFilesInObjectRequest>,
    ) -> Result<Response<pb::ListFilesInObjectResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_unpaged(request.page_token.as_ref(), request.page_size)?;
        let object_id = decode_object_id(request.object_id.as_slice())?;
        let index = self.state.index()?;
        index
            .get_native_object(object_id.as_str())
            .map_err(status_from_state_error)?
            .ok_or_else(|| Status::not_found("object not found"))?;
        let files = index
            .list_native_object_files(object_id.as_str())
            .map_err(status_from_state_error)?
            .into_iter()
            .map(native_object_file_to_proto)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Response::new(pb::ListFilesInObjectResponse {
            files,
            next_page_token: None,
        }))
    }

    async fn get_file(
        &self,
        request: Request<pb::GetFileRequest>,
    ) -> Result<Response<pb::FileRecord>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        let object_id = decode_object_id(request.object_id.as_slice())?;
        let index = self.state.index()?;
        index
            .get_native_object(object_id.as_str())
            .map_err(status_from_state_error)?
            .ok_or_else(|| Status::not_found("object not found"))?;
        let file = match request
            .key
            .ok_or_else(|| Status::invalid_argument("missing file lookup key"))?
        {
            pb::get_file_request::Key::FileId(file_id) => {
                let file_id = decode_text_id(file_id.as_slice(), "file_id")?;
                index
                    .get_native_object_file(object_id.as_str(), file_id.as_str())
                    .map_err(status_from_state_error)?
            }
            pb::get_file_request::Key::Path(path) => {
                if path.is_empty() {
                    return Err(Status::invalid_argument("path must not be empty"));
                }
                index
                    .list_native_object_files(object_id.as_str())
                    .map_err(status_from_state_error)?
                    .into_iter()
                    .find(|file| file.path == path)
            }
        }
        .ok_or_else(|| Status::not_found("object file not found"))?;
        Ok(Response::new(native_object_file_to_proto(file)?))
    }

    type EnumerateUnitsStream =
        Pin<Box<dyn Stream<Item = Result<pb::CatalogUnit, Status>> + Send + 'static>>;

    async fn enumerate_units(
        &self,
        request: Request<pb::EnumerateUnitsRequest>,
    ) -> Result<Response<Self::EnumerateUnitsStream>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_enumerate_units_scope_is_all(&request)?;
        if request.refresh_from_source {
            return Err(Status::unimplemented(
                "source refresh is not wired in this slice",
            ));
        }
        let filter = catalog_unit_filter(request.origin_filter);
        Ok(Response::new(catalog_unit_stream(
            self.state.index_path(),
            filter,
        )))
    }

    async fn get_catalog_unit(
        &self,
        request: Request<pb::GetCatalogUnitRequest>,
    ) -> Result<Response<pb::CatalogUnit>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let unit_id = decode_text_id(&request.into_inner().unit_id, "unit_id")?;
        let unit = self
            .state
            .index()?
            .get_catalog_unit(unit_id.as_str())
            .map_err(|err| Status::internal(err.to_string()))?
            .ok_or_else(|| Status::not_found("catalog unit not found"))?;
        Ok(Response::new(catalog_unit_to_proto(unit)?))
    }

    async fn list_entries_in_unit(
        &self,
        request: Request<pb::ListEntriesInUnitRequest>,
    ) -> Result<Response<pb::ListEntriesInUnitResponse>, Status> {
        authorize_request(&request, AuthPermission::Read)?;
        let request = request.into_inner();
        ensure_unpaged(request.page_token.as_ref(), request.page_size)?;
        let unit_id = decode_text_id(&request.unit_id, "unit_id")?;
        let unit = self
            .state
            .index()?
            .get_catalog_unit(unit_id.as_str())
            .map_err(|err| Status::internal(err.to_string()))?
            .ok_or_else(|| Status::not_found("catalog unit not found"))?;
        let foreign_formats = self.state.foreign_formats.clone();
        blocking_status(move || list_entries_for_unit(unit, &foreign_formats)).await
    }
}

/// Keep durable operation semantics while exposing process-local verification progress.
fn overlay_operation(state: &ApiState, mut stored: pb::OperationStatus) -> pb::OperationStatus {
    if !matches!(
        stored.operation_kind.as_str(),
        "tape_verification" | "finalize_tape"
    ) {
        return stored;
    }
    if stored.operation_kind == "finalize_tape"
        && stored.state == pb::OperationState::Succeeded as i32
    {
        return stored;
    }
    let live = Uuid::from_slice(&stored.operation_id)
        .ok()
        .and_then(|id| state.operations.latest(&id));
    if let Some(live) = live {
        stored.progress = live.progress.clone();
        stored.created_at = live.created_at;
        stored.updated_at = live.updated_at;
        if crate::operations::is_terminal(&live) {
            stored.state = live.state;
            stored.error_summary = live.error_summary;
        }
    }
    stored
}

/// Convert durable quarantine evidence for status and release responses.
pub(crate) fn tape_io_fence_to_proto(
    record: remanence_state::TapeIoFenceRecord,
) -> pb::TapeIoFence {
    pb::TapeIoFence {
        quarantine_id: record.quarantine_id,
        tape_uuid: record.tape_uuid,
        barcode: record.barcode,
        endpoint_key: record.endpoint.map(|key| key.encode()),
        reason: record.reason,
        state: record.state,
        created_at_utc: record.created_at_utc,
        updated_at_utc: record.updated_at_utc,
        release_ack: record.release_ack,
        evidence_json: record.evidence_json,
        fence_id: record.fence_id,
    }
}
