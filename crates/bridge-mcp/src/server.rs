use std::sync::Arc;
use std::time::Duration;

use bridge_coordinator::params::{InjectParams, OpParams, PermitParams};
use bridge_coordinator::session_manager::ResetOutcome;
use bridge_coordinator::Coordinator;
use bridge_core::error::BridgeError;
use bridge_core::ids::{AttemptId, ContextId, TaskId};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::transport;

pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Drive the MCP protocol over a read/write pair.
///
/// The only writes performed by this adapter are framed JSON replies written through `write`.
/// Clean EOF triggers Coordinator shutdown with no drain; truncated/invalid frames stop the
/// loop without treating them as EOF.
pub async fn serve<R, W>(read: R, write: W, coord: Arc<Coordinator>) -> Result<(), BridgeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_eof_grace(read, write, coord, Duration::ZERO).await
}

/// [`serve`] with a bounded drain on clean EOF: no further request is read, in-flight detached
/// workflows get up to `eof_grace` to finish and persist, and anything still running at the
/// deadline is cancelled as in `serve`. A zero grace cancels immediately.
pub async fn serve_with_eof_grace<R, W>(
    read: R,
    write: W,
    coord: Arc<Coordinator>,
    eof_grace: Duration,
) -> Result<(), BridgeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_eof_grace_until(read, write, coord, eof_grace, std::future::pending()).await
}

/// [`serve_with_eof_grace`] where `stop` ends the drain early: if it resolves during the EOF
/// grace the coordinator shuts down at once (live runs cancelled, warm sessions released).
/// `stop` is polled only during the grace, never while requests are being served.
pub async fn serve_with_eof_grace_until<R, W, S>(
    read: R,
    mut write: W,
    coord: Arc<Coordinator>,
    eof_grace: Duration,
    stop: S,
) -> Result<(), BridgeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: std::future::Future<Output = ()>,
{
    let mut reader = crate::framing::FrameReader::new(read, MAX_FRAME);
    let mut lc = transport::Lifecycle::default();
    loop {
        match reader.next().await {
            None => {
                tokio::select! {
                    _ = coord.drain_workflows(eof_grace) => {}
                    _ = stop => {}
                }
                coord.shutdown().await;
                break;
            }
            Some(Err(_)) => break,
            Some(Ok(msg)) => {
                let reply = if is_tools_call(&msg) && lc.is_initialized() {
                    Some(dispatch(&msg["id"], &msg["params"], &coord).await)
                } else if let Some(reply) = lc.handle_meta(&msg) {
                    Some(reply)
                } else if msg.get("id").is_some() && msg.get("method").is_some() {
                    Some(transport::unknown_method(&msg["id"]))
                } else {
                    None
                };
                if let Some(reply) = reply {
                    let mut buf = match serde_json::to_vec(&reply) {
                        Ok(buf) => buf,
                        Err(_) => {
                            coord.shutdown().await;
                            return Err(BridgeError::FrameError);
                        }
                    };
                    buf.push(b'\n');
                    if write.write_all(&buf).await.is_err() {
                        coord.shutdown().await;
                        return Err(BridgeError::FrameError);
                    }
                    let _ = write.flush().await;
                }
            }
        }
    }
    Ok(())
}

fn is_tools_call(msg: &Value) -> bool {
    msg.get("method").and_then(|m| m.as_str()) == Some("tools/call")
}

async fn dispatch(id: &Value, params: &Value, coord: &Coordinator) -> Value {
    let tool = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let result = match tool {
        "run" => match (
            OpParams::from_mcp_args(&args),
            bridge_coordinator::params::attempt_identity_from_mcp_args(&args),
        ) {
            (Ok(p), Ok(identity)) => {
                let locator = identity.clone();
                coord
                    .prompt_with_identity_outcome(p, identity)
                    .await
                    .map_err(|failure| failure.surfaced_error())
                    .map(|o| {
                        json!({
                            "text": o.text,
                            "stop_reason": o.stop_reason,
                            "context": o.context.as_str(),
                            "execution_id": locator.execution_id.as_str(),
                            "attempt_id": locator.attempt_id.as_str(),
                            "attempt_ordinal": locator.ordinal,
                        })
                    })
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        "continue" => match (
            OpParams::from_mcp_args_for_continue(&args),
            bridge_coordinator::params::attempt_identity_from_mcp_args(&args),
        ) {
            (Ok(p), Ok(identity)) => {
                let locator = identity.clone();
                coord
                    .continue_turn_with_identity_outcome(p, identity)
                    .await
                    .map_err(|failure| failure.surfaced_error())
                    .map(|o| {
                        json!({
                            "text": o.text,
                            "stop_reason": o.stop_reason,
                            "context": o.context.as_str(),
                            "execution_id": locator.execution_id.as_str(),
                            "attempt_id": locator.attempt_id.as_str(),
                            "attempt_ordinal": locator.ordinal,
                        })
                    })
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        "inject" => match coord
            .refuse_governed_unsupported_route()
            .and_then(|()| InjectParams::from_mcp_args(&args))
        {
            Ok(p) => coord
                .inject(p.into_request())
                .await
                .map(|queued| json!({ "queued": queued })),
            Err(e) => Err(e),
        },
        "permit" => match PermitParams::from_mcp_args(&args) {
            Ok(p) => coord
                .permit(p)
                .await
                .map(|resolved| json!({ "resolved": resolved })),
            Err(e) => Err(e),
        },
        "run_workflow" => match (
            OpParams::from_mcp_args_for_workflow(&args),
            bridge_coordinator::params::attempt_identity_from_mcp_args(&args),
        ) {
            (Ok(p), Ok(identity)) => {
                coord
                    .run_workflow_with_identity(p, identity)
                    .await
                    .map(|locator| {
                        json!({
                            "task_id": locator.task_id.as_str(),
                            "execution_id": locator.execution_id.as_str(),
                            "attempt_id": locator.attempt_id.as_str(),
                            "attempt_ordinal": locator.attempt_ordinal,
                            "parent_attempt_id": locator.parent_attempt_id,
                            "telemetry_unavailable": locator.telemetry_unavailable,
                        })
                    })
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        "status" => match parse_status_args(&args) {
            Ok(StatusArgs::Context(ctx)) => coord
                .status(Some(ctx), None)
                .await
                .map(|dto| serde_json::to_value(dto).unwrap_or_default()),
            Ok(StatusArgs::Task(task)) => coord
                .status(None, Some(task))
                .await
                .map(|dto| serde_json::to_value(dto).unwrap_or_default()),
            Ok(StatusArgs::Attempt(attempt)) => coord
                .attempt_status(&attempt)
                .await
                .map(|record| serde_json::to_value(record).unwrap_or_default()),
            Err(e) => Err(e),
        },
        "clear" => match parse_ctx(&args) {
            // mcp SessionClear has no force flag → non-force clear (force = false).
            Ok(ctx) => coord.clear(ctx, false).await.map(|out| match out {
                ResetOutcome::Cleared { generation } => json!({ "generation": generation }),
                ResetOutcome::NotFound => json!({ "not_found": true }),
            }),
            Err(e) => Err(e),
        },
        "cancel_task" => match parse_task(&args) {
            Ok(task) => coord
                .cancel_task(task)
                .await
                .map(|cancelled| json!({ "cancelled": cancelled })),
            Err(e) => Err(e),
        },
        "handoff_preview" => match parse_ctx(&args) {
            Ok(ctx) => coord
                .handoff_preview(&ctx)
                .await
                .map(|seed| json!({ "seed": seed })),
            Err(e) => Err(e),
        },
        other => return transport::iserror(id, format!("unknown tool {other}")),
    };

    match result {
        Ok(body) => transport::ok(id, body),
        Err(e) => transport::iserror(id, e.client_message()),
    }
}

enum StatusArgs {
    Context(ContextId),
    Task(TaskId),
    Attempt(AttemptId),
}

fn parse_status_args(args: &Value) -> Result<StatusArgs, BridgeError> {
    let context = args
        .get("context")
        .and_then(Value::as_str)
        .map(ContextId::parse)
        .transpose()
        .map_err(|_| BridgeError::InvalidRequest { field: "context" })?;
    let task = args
        .get("task_id")
        .and_then(Value::as_str)
        .map(TaskId::parse)
        .transpose()
        .map_err(|_| BridgeError::InvalidRequest { field: "task_id" })?;
    let attempt = args
        .get("attempt_id")
        .and_then(Value::as_str)
        .map(AttemptId::parse)
        .transpose()
        .map_err(|_| BridgeError::InvalidRequest {
            field: "attempt_id",
        })?;
    match (context, task, attempt) {
        (Some(context), None, None) => Ok(StatusArgs::Context(context)),
        (None, Some(task), None) => Ok(StatusArgs::Task(task)),
        (None, None, Some(attempt)) => Ok(StatusArgs::Attempt(attempt)),
        _ => Err(BridgeError::InvalidRequest {
            field: "context|task_id|attempt_id (exactly one)",
        }),
    }
}

fn parse_ctx(args: &Value) -> Result<ContextId, BridgeError> {
    args.get("context")
        .and_then(|v| v.as_str())
        .ok_or(BridgeError::InvalidRequest { field: "context" })
        .and_then(ContextId::parse)
        .map_err(|_| BridgeError::InvalidRequest { field: "context" })
}

fn parse_task(args: &Value) -> Result<TaskId, BridgeError> {
    args.get("task_id")
        .and_then(|v| v.as_str())
        .ok_or(BridgeError::InvalidRequest { field: "task_id" })
        .and_then(TaskId::parse)
        .map_err(|_| BridgeError::InvalidRequest { field: "task_id" })
}
