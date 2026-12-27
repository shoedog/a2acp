use super::*;

#[derive(serde::Serialize)]
pub(super) struct TurnLogRowDto {
    pub(super) turn_id: String,
    pub(super) session_id: String,
    pub(super) task_id: Option<String>,
    pub(super) workflow: Option<String>,
    pub(super) node: Option<String>,
    pub(super) attempt: u32,
    pub(super) agent: String,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) mode: Option<String>,
    pub(super) prompt_id: Option<String>,
    pub(super) started_ms: Option<i64>,
    pub(super) completed_ms: Option<i64>,
    pub(super) latency_ms: Option<u64>,
    pub(super) ttft_ms: Option<u64>,
    pub(super) outcome: Option<String>,
    pub(super) failure_class: Option<String>,
    pub(super) input_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
    pub(super) thought_tokens: Option<u64>,
    pub(super) cached_read_tokens: Option<u64>,
    pub(super) cached_write_tokens: Option<u64>,
    pub(super) cost_amount: Option<f64>,
    pub(super) cost_currency: Option<String>,
    pub(super) traceparent: Option<String>,
}

impl From<bridge_core::task_store::TurnLogRow> for TurnLogRowDto {
    fn from(row: bridge_core::task_store::TurnLogRow) -> Self {
        Self {
            turn_id: row.turn_id.as_str().to_string(),
            session_id: row.session_id.as_str().to_string(),
            task_id: row.task_id.map(|t| t.as_str().to_string()),
            workflow: row.workflow,
            node: row.node,
            attempt: row.attempt,
            agent: row.agent,
            model: row.model,
            effort: row.effort,
            mode: row.mode,
            prompt_id: row.prompt_id,
            started_ms: row.started_ms,
            completed_ms: row.completed_ms,
            latency_ms: row.latency_ms,
            ttft_ms: row.ttft_ms,
            outcome: row.outcome,
            failure_class: row.failure_class,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            thought_tokens: row.thought_tokens,
            cached_read_tokens: row.cached_read_tokens,
            cached_write_tokens: row.cached_write_tokens,
            cost_amount: row.cost_amount,
            cost_currency: row.cost_currency,
            traceparent: row.traceparent.map(|tp| tp.to_header_value()),
        }
    }
}

pub(super) async fn turn_row(
    State(srv): State<Arc<InboundServer>>,
    Path(turn_id_raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let mut caller = "unauthenticated".to_string();
    let response = match trace_authorize(&srv, &headers) {
        Ok(auth) => {
            caller = auth.caller_id().as_str().to_string();
            let turn_id = match bridge_core::ids::TurnId::parse(turn_id_raw.clone()) {
                Ok(id) => id,
                Err(_) => {
                    let response = trace_error_response(StatusCode::NOT_FOUND);
                    audit_trace_fetch(
                        &caller,
                        "turn_row",
                        None,
                        Some(&turn_id_raw),
                        None,
                        StatusCode::NOT_FOUND,
                        0,
                    );
                    return response;
                }
            };
            match srv.task_store().turn_log_row(&turn_id).await {
                Ok(Some(row)) => {
                    let body = serde_json::to_value(TurnLogRowDto::from(row))
                        .unwrap_or_else(|_| serde_json::json!({ "error": "serialization failed" }));
                    let bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
                    let response = trace_json_response(StatusCode::OK, body);
                    audit_trace_fetch(
                        &caller,
                        "turn_row",
                        None,
                        Some(turn_id.as_str()),
                        None,
                        StatusCode::OK,
                        bytes,
                    );
                    return response;
                }
                Ok(None) => trace_error_response(StatusCode::NOT_FOUND),
                Err(_) => trace_error_response(StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
        Err(response) => *response,
    };

    let status = response.status();
    audit_trace_fetch(
        &caller,
        "turn_row",
        None,
        Some(&turn_id_raw),
        None,
        status,
        0,
    );
    response
}

pub(super) async fn task_journal_jsonl(
    State(srv): State<Arc<InboundServer>>,
    Path(task_id_raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let mut caller = "unauthenticated".to_string();
    let _auth = match trace_authorize(&srv, &headers) {
        Ok(auth) => {
            caller = auth.caller_id().as_str().to_string();
            auth
        }
        Err(response) => {
            let status = response.status();
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(&task_id_raw),
                None,
                None,
                status,
                0,
            );
            return *response;
        }
    };

    let task_id = match TaskId::parse(task_id_raw.clone()) {
        Ok(id) => id,
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(&task_id_raw),
                None,
                None,
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
    };

    let rec = match srv.task_store().get(&task_id).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            return trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    match srv
        .task_store()
        .journal_jsonl_bounded(
            &task_id,
            srv.trace_config.journal_max_events,
            srv.trace_config.journal_max_bytes,
        )
        .await
    {
        Ok(bridge_core::task_store::JournalRead::Body {
            jsonl,
            events,
            bytes,
        }) => {
            if events == 0 && rec.status.is_terminal() {
                audit_trace_fetch(
                    &caller,
                    "task_journal_jsonl",
                    Some(task_id.as_str()),
                    None,
                    None,
                    StatusCode::NOT_FOUND,
                    0,
                );
                return trace_empty_response(StatusCode::NOT_FOUND);
            }
            let response = trace_ndjson_response(jsonl);
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::OK,
                bytes as usize,
            );
            response
        }
        Ok(bridge_core::task_store::JournalRead::TooLarge { events, bytes }) => {
            let (response, body_len) = trace_too_large_response("journal", bytes, Some(events));
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::PAYLOAD_TOO_LARGE,
                body_len,
            );
            response
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(super) async fn task_artifact(
    State(srv): State<Arc<InboundServer>>,
    Path((task_id_raw, node_raw)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut caller = "unauthenticated".to_string();
    let _auth = match trace_authorize(&srv, &headers) {
        Ok(auth) => {
            caller = auth.caller_id().as_str().to_string();
            auth
        }
        Err(response) => {
            let status = response.status();
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(&task_id_raw),
                None,
                Some(&node_raw),
                status,
                0,
            );
            return *response;
        }
    };

    let task_id = match TaskId::parse(task_id_raw.clone()) {
        Ok(id) => id,
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(&task_id_raw),
                None,
                Some(&node_raw),
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
    };
    let node = match bridge_core::ids::NodeId::parse(node_raw.clone()) {
        Ok(node) => node,
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(&node_raw),
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
    };

    let rec = match srv.task_store().get(&task_id).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            return trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let allowed = if let Some(spec_json) = rec.workflow_spec_json.as_deref() {
        match bridge_coordinator::detached::workflow_spec_node_ids(spec_json) {
            Ok(nodes) => nodes.contains(&node),
            Err(_) => false,
        }
    } else {
        match srv.task_store().node_checkpoint_nodes(&task_id).await {
            Ok(nodes) => nodes.iter().any(|candidate| candidate == &node),
            Err(_) => {
                audit_trace_fetch(
                    &caller,
                    "task_artifact",
                    Some(task_id.as_str()),
                    None,
                    Some(node.as_str()),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    0,
                );
                return trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    };

    if !allowed {
        audit_trace_fetch(
            &caller,
            "task_artifact",
            Some(task_id.as_str()),
            None,
            Some(node.as_str()),
            StatusCode::NOT_FOUND,
            0,
        );
        return trace_empty_response(StatusCode::NOT_FOUND);
    }

    match srv
        .task_store()
        .node_checkpoint_output(&task_id, &node, srv.trace_config.artifact_max_bytes)
        .await
    {
        Ok(Some(bridge_core::task_store::NodeCheckpointOutput::Found {
            output, bytes, ..
        })) => {
            let response = trace_text_response(output);
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::OK,
                bytes as usize,
            );
            response
        }
        Ok(Some(bridge_core::task_store::NodeCheckpointOutput::TooLarge { bytes })) => {
            let (response, body_len) = trace_too_large_response("artifact", bytes, None);
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::PAYLOAD_TOO_LARGE,
                body_len,
            );
            response
        }
        Ok(None) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::NOT_FOUND,
                0,
            );
            trace_empty_response(StatusCode::NOT_FOUND)
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Point-in-time operational snapshot returned by `GET /admin/drain` and `POST /admin/drain`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DrainStatus {
    pub draining: bool,
    pub drained: bool,
    pub exit_when_drained: bool,
    pub active_admissions: usize,
    pub in_flight_sessions: usize,
    pub idle_sessions: usize,
    pub warm_sessions: usize,
    pub cleanup_failed_sessions: usize,
    pub active_workflows: usize,
    pub active_batches: usize,
    pub working_tasks: usize,
    pub task_store_error: bool,
}

pub(super) fn default_true() -> bool {
    true
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct AdminDrainRequest {
    #[serde(default = "default_true")]
    pub(super) exit_when_drained: bool,
}

pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) fn authorize_admin_http(
    srv: &InboundServer,
    headers: &HeaderMap,
) -> Result<(), StatusCode> {
    let Some(token) = bearer_token(headers) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    match &srv.admin_token {
        AdminTokenPolicy::DenyAll => Err(StatusCode::UNAUTHORIZED),
        AdminTokenPolicy::Required(expected) => {
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                Ok(())
            } else {
                Err(StatusCode::UNAUTHORIZED)
            }
        }
        AdminTokenPolicy::None => srv
            .auth
            .authorize(&InboundRequest::with_token(&token))
            .map(|_| ())
            .map_err(|_| StatusCode::UNAUTHORIZED),
    }
}

pub(super) fn authorize_admin_rpc(
    srv: &InboundServer,
    headers: &HeaderMap,
) -> Result<(), BridgeError> {
    match &srv.admin_token {
        AdminTokenPolicy::DenyAll => Err(BridgeError::AuthRequired {
            request_id: "admin-auth".into(),
        }),
        AdminTokenPolicy::Required(expected) => {
            let Some(token) = bearer_token(headers) else {
                return Err(BridgeError::AuthRequired {
                    request_id: "admin-auth".into(),
                });
            };
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                Ok(())
            } else {
                Err(BridgeError::AuthRequired {
                    request_id: "admin-auth".into(),
                })
            }
        }
        AdminTokenPolicy::None => authorize_headers(srv, headers),
    }
}

pub(super) async fn session_list_payload(srv: &InboundServer) -> Value {
    let sessions = srv.coordinator().list_sessions().await;
    let in_flight_count = sessions.iter().filter(|s| s.in_flight).count();
    json!({
        "draining": srv.drain.is_draining(),
        "count": sessions.len(),
        "inFlightCount": in_flight_count,
        "sessions": sessions,
    })
}

pub(super) async fn admin_sessions(
    State(srv): State<Arc<InboundServer>>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = authorize_admin_http(&srv, &headers) {
        return status.into_response();
    }
    (StatusCode::OK, Json(session_list_payload(&srv).await)).into_response()
}

pub(super) async fn admin_drain_status(
    State(srv): State<Arc<InboundServer>>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = authorize_admin_http(&srv, &headers) {
        return status.into_response();
    }
    (StatusCode::OK, Json(srv.drain_status().await)).into_response()
}

pub(super) async fn admin_drain_start(
    State(srv): State<Arc<InboundServer>>,
    req: axum::extract::Request,
) -> Response {
    // Authenticate BEFORE reading the request body so unauthenticated oversized requests return
    // 401 rather than leaking body-limit 413 responses.
    if let Err(status) = authorize_admin_http(&srv, req.headers()) {
        return status.into_response();
    }
    let body = match axum::body::to_bytes(req.into_body(), 4096).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let parsed_req = if body.is_empty() {
        AdminDrainRequest {
            exit_when_drained: true,
        }
    } else {
        let raw_val = match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid drain request body" })),
                )
                    .into_response();
            }
        };
        match serde_json::from_value::<AdminDrainRequest>(raw_val) {
            Ok(parsed) => parsed,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid drain request body" })),
                )
                    .into_response();
            }
        }
    };
    srv.start_drain(parsed_req.exit_when_drained);
    (StatusCode::OK, Json(srv.drain_status().await)).into_response()
}

pub(super) fn draining_response(id: Value) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(axum::http::header::RETRY_AFTER, "5")],
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32003,
                "message": "server is draining; not accepting new work",
                "data": { "reason": "server_draining" },
            }
        })),
    )
        .into_response()
}

pub(super) async fn metrics(State(srv): State<Arc<InboundServer>>, headers: HeaderMap) -> Response {
    let Some(endpoint) = srv.metrics_endpoint.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(token) = bearer_token(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if srv
        .auth
        .authorize(&InboundRequest::with_token(&token))
        .is_err()
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    match endpoint.render() {
        Ok(body) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4",
            )],
            body,
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(target: "bridge_a2a_inbound::server", error = %e, "metrics exposition failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
