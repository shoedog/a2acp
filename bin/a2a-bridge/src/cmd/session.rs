use crate::*;

pub(crate) async fn session_cmd(args: &[String]) -> Result<(), BoxError> {
    let sub = args
        .first()
        .map(|s| s.as_str())
        .ok_or("session: missing subcommand (list|status|handoff-preview|release|cancel|clear|compact|inject|permit)")?;
    let url = flag(args, "--url").unwrap_or("http://127.0.0.1:8080");
    let (method, params) = build_session_rpc(args)?;
    let admin_token = if let Some(env_name) = flag(args, "--admin-token-env") {
        let value = std::env::var(env_name)
            .map_err(|_| format!("session {sub}: admin token env var {env_name:?} is not set"))?;
        if value.is_empty() {
            return Err(format!("session {sub}: admin token env var {env_name:?} is empty").into());
        }
        Some(value)
    } else if sub == "list" {
        std::env::var("A2A_BRIDGE_ADMIN_TOKEN")
            .ok()
            .filter(|v| !v.is_empty())
    } else {
        None
    };
    let v = match admin_token {
        Some(token) => rpc_call_with_bearer(url, &token, method, params).await?,
        None => rpc_call(url, method, params).await?,
    };
    if let Some(err) = v.get("error") {
        return Err(format!("session {sub} failed: {err}").into());
    }
    println!("{}", serde_json::to_string_pretty(&v["result"])?);
    Ok(())
}

pub(crate) async fn rpc_call_with_bearer(
    url: &str,
    bearer: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, BoxError> {
    A2aClient::new(url, bearer, std::time::Duration::from_secs(30))
        .rpc(method, params)
        .await
        .map_err(|e| -> BoxError {
            match e {
                ClientError::Transport(_) => {
                    format!("cannot reach serve at {url} — is `a2a-bridge serve` running? ({e})")
                        .into()
                }
                ClientError::Decode(_) => format!("bad response: {e}").into(),
                ClientError::Status { .. } => e.to_string().into(),
            }
        })
}

pub(crate) fn build_session_rpc(
    args: &[String],
) -> Result<(&'static str, serde_json::Value), BoxError> {
    let sub = args
        .first()
        .map(|s| s.as_str())
        .ok_or("session: missing subcommand (list|status|handoff-preview|release|cancel|clear|compact|inject|permit)")?;
    match sub {
        "list" => Ok(("SessionList", serde_json::json!({}))),
        "status" | "handoff-preview" | "release" | "cancel" | "clear" | "compact" => {
            let ctx = args.get(1).cloned().ok_or("session: missing <contextId>")?;
            let method = match sub {
                "status" => "SessionStatus",
                "handoff-preview" => "SessionHandoffPreview",
                "release" => "SessionRelease",
                "cancel" => "SessionCancel",
                "clear" => "SessionClear",
                "compact" => "SessionCompact",
                _ => unreachable!(),
            };
            let force = args.iter().any(|a| a == "--force");
            let params = if sub == "clear" {
                serde_json::json!({ "contextId": ctx, "force": force })
            } else {
                serde_json::json!({ "contextId": ctx })
            };
            Ok((method, params))
        }
        "inject" => build_session_inject_rpc(args),
        "permit" => build_session_permit_rpc(args),
        other => Err(format!("session: unknown subcommand {other:?}").into()),
    }
}

pub(crate) fn build_session_inject_rpc(
    args: &[String],
) -> Result<(&'static str, serde_json::Value), BoxError> {
    let ctx = args
        .get(1)
        .cloned()
        .ok_or("session inject: missing <contextId>")?;
    let input_path = flag(args, "--input").ok_or("session inject: --input <file> required")?;
    let text = std::fs::read_to_string(input_path)?;
    let mut params = serde_json::json!({
        "contextId": ctx,
        "text": text,
        "mode": if args.iter().any(|a| a == "--append") {
            "append_next_turn"
        } else {
            "prepend_next_turn"
        }
    });
    if let Some(dedupe) = flag(args, "--dedupe") {
        params["dedupeKey"] = serde_json::Value::String(dedupe.to_string());
    }
    Ok(("SessionInject", params))
}

pub(crate) fn build_session_permit_rpc(
    args: &[String],
) -> Result<(&'static str, serde_json::Value), BoxError> {
    let request_id = args
        .get(1)
        .cloned()
        .ok_or("session permit: missing <requestId>")?;
    let context =
        flag(args, "--context").ok_or("session permit: --context <contextId> required")?;
    let generation: u64 = flag(args, "--generation")
        .ok_or("session permit: --generation <n> required")?
        .parse()
        .map_err(|_| "session permit: invalid --generation")?;
    let op = flag(args, "--op").ok_or("session permit: --op <operationId> required")?;
    let mut selected = Vec::new();
    if args.iter().any(|a| a == "--approve") {
        selected.push("approve");
    }
    if args.iter().any(|a| a == "--deny") {
        selected.push("deny");
    }
    if flag(args, "--modify").is_some() {
        selected.push("modify");
    }
    if args.iter().any(|a| a == "--escalate") {
        selected.push("escalate");
    }
    if selected.len() != 1 {
        return Err(
            "session permit: choose exactly one of --approve|--deny|--modify <id>|--escalate"
                .into(),
        );
    }

    let decision = match selected[0] {
        "approve" => {
            let mut d = serde_json::json!({ "decision": "approve" });
            if let Some(option) = flag(args, "--option") {
                d["optionId"] = serde_json::Value::String(option.to_string());
            }
            d
        }
        "deny" => {
            let mut d = serde_json::json!({ "decision": "deny" });
            if let Some(option) = flag(args, "--option") {
                d["optionId"] = serde_json::Value::String(option.to_string());
            }
            if let Some(reason) = flag(args, "--reason") {
                d["reason"] = serde_json::Value::String(reason.to_string());
            }
            d
        }
        "modify" => serde_json::json!({
            "decision": "modify",
            "optionId": flag(args, "--modify").expect("selected modify has a value")
        }),
        "escalate" => {
            let mut d = serde_json::json!({ "decision": "escalate" });
            if let Some(reason) = flag(args, "--reason") {
                d["reason"] = serde_json::Value::String(reason.to_string());
            }
            d
        }
        _ => unreachable!(),
    };

    Ok((
        "SessionPermit",
        serde_json::json!({
            "contextId": context,
            "generation": generation,
            "op": op,
            "requestId": request_id,
            "decision": decision
        }),
    ))
}
