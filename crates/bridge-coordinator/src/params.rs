use bridge_core::domain::{AgentOverride, Effort, InjectMode, InjectRequest, PermitDecision};
use bridge_core::error::BridgeError;
use bridge_core::ids::{AgentId, ContextId, OperationId};
use bridge_core::session_cwd::SessionCwd;
use bridge_core::turn_liveness::{parse_liveness_secs_v1, LivenessOverrideV1, TurnLivenessValueV1};

/// D1 typed operation params.
///
/// The typed surface over `AgentOverride`/`SessionCwd`, populated identically
/// from MCP arguments / CLI flags / A2A `a2a-bridge.*` metadata. `cwd` is the
/// raw string; shape and allowed-root validation are handled by `validate_cwd`.
/// `workflow`/`skill` select the route.
#[derive(Debug, Clone)]
pub struct OpParams {
    pub workflow: Option<String>,
    pub skill: Option<String>,
    pub input: String,
    pub context: Option<ContextId>,
    pub fork_from: Option<ContextId>,
    pub handoff_from: Option<ContextId>,
    pub agent: Option<AgentId>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub mode: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InjectParams {
    pub context: ContextId,
    pub text: String,
    pub mode: InjectMode,
    pub dedupe_key: Option<String>,
}

impl InjectParams {
    pub fn from_mcp_args(v: &serde_json::Value) -> Result<Self, BridgeError> {
        Self::from_value(v, "context")
    }

    pub fn from_a2a(v: &serde_json::Value) -> Result<Self, BridgeError> {
        Self::from_value(v, "contextId")
    }

    fn from_value(v: &serde_json::Value, context_field: &'static str) -> Result<Self, BridgeError> {
        let context = string_field(v, context_field)
            .ok_or(BridgeError::InvalidRequest {
                field: context_field,
            })
            .and_then(|raw| {
                ContextId::parse(raw).map_err(|_| BridgeError::InvalidRequest {
                    field: context_field,
                })
            })?;
        let text = string_field(v, "text")
            .ok_or(BridgeError::InvalidRequest { field: "text" })?
            .to_string();
        let mode = parse_inject_mode(v)?;
        let dedupe_key = string_field(v, "dedupeKey").map(str::to_string);
        Ok(Self {
            context,
            text,
            mode,
            dedupe_key,
        })
    }

    pub fn into_request(self) -> InjectRequest {
        InjectRequest {
            context: self.context,
            text: self.text,
            mode: self.mode,
            dedupe_key: self.dedupe_key,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PermitParams {
    pub context: ContextId,
    pub generation: u64,
    pub op: OperationId,
    pub request_id: String,
    pub decision: PermitDecision,
}

impl PermitParams {
    pub fn from_mcp_args(v: &serde_json::Value) -> Result<Self, BridgeError> {
        Self::from_value(v, "context")
    }

    pub fn from_a2a(v: &serde_json::Value) -> Result<Self, BridgeError> {
        Self::from_value(v, "contextId")
    }

    fn from_value(v: &serde_json::Value, context_field: &'static str) -> Result<Self, BridgeError> {
        let context = string_field(v, context_field)
            .ok_or(BridgeError::InvalidRequest {
                field: context_field,
            })
            .and_then(|raw| {
                ContextId::parse(raw).map_err(|_| BridgeError::InvalidRequest {
                    field: context_field,
                })
            })?;
        let generation =
            v.get("generation")
                .and_then(|x| x.as_u64())
                .ok_or(BridgeError::InvalidRequest {
                    field: "generation",
                })?;
        let op = string_field(v, "op")
            .ok_or(BridgeError::InvalidRequest { field: "op" })
            .and_then(|raw| {
                OperationId::parse(raw).map_err(|_| BridgeError::InvalidRequest { field: "op" })
            })?;
        let request_id = string_field(v, "requestId")
            .ok_or(BridgeError::InvalidRequest { field: "requestId" })?
            .to_string();
        let decision_value = v
            .get("decision")
            .cloned()
            .ok_or(BridgeError::InvalidRequest { field: "decision" })?;
        let decision = serde_json::from_value::<PermitDecision>(decision_value)
            .map_err(|_| BridgeError::InvalidRequest { field: "decision" })?;
        Ok(Self {
            context,
            generation,
            op,
            request_id,
            decision,
        })
    }
}

pub fn attempt_identity_from_mcp_args(
    value: &serde_json::Value,
) -> Result<bridge_core::ids::AttemptIdentity, BridgeError> {
    let execution = string_field(value, "execution_id").ok_or(BridgeError::InvalidRequest {
        field: "execution_id",
    })?;
    let attempt = string_field(value, "attempt_id").ok_or(BridgeError::InvalidRequest {
        field: "attempt_id",
    })?;
    Ok(bridge_core::ids::AttemptIdentity {
        execution_id: bridge_core::ids::ExecutionId::parse(execution)?,
        attempt_id: bridge_core::ids::AttemptId::parse(attempt)?,
        ordinal: 0,
        parent_attempt_id: None,
    })
}

impl OpParams {
    /// From an MCP `tools/call` arguments object.
    pub fn from_mcp_args(v: &serde_json::Value) -> Result<Self, BridgeError> {
        let input = string_field(v, "input")
            .ok_or(BridgeError::InvalidRequest { field: "input" })?
            .to_string();
        Ok(Self {
            workflow: optional_string_field(v, "workflow")?.map(str::to_string),
            skill: optional_string_field(v, "skill")?.map(str::to_string),
            input,
            context: parse_optional_context_field(v, "context")?,
            fork_from: parse_non_null_optional_context_field(v, "fork_from")?,
            handoff_from: parse_non_null_optional_context_field(v, "handoff_from")?,
            agent: parse_agent(optional_string_field(v, "agent")?)?,
            model: optional_string_field(v, "model")?.map(str::to_string),
            effort: parse_effort(optional_string_field(v, "effort")?)?,
            mode: optional_string_field(v, "mode")?.map(str::to_string),
            cwd: optional_string_field(v, "cwd")?.map(str::to_string),
        })
    }

    /// The `continue` form accepts only `context`, `input`, and optional `model`/`effort`
    /// (plus attempt identity) and rejects fields that cannot change on a retained session.
    pub fn from_mcp_args_for_continue(v: &serde_json::Value) -> Result<Self, BridgeError> {
        let p = Self::from_mcp_args(v)?;
        if p.fork_from.is_some() {
            return Err(BridgeError::InvalidRequest { field: "fork_from" });
        }
        if p.handoff_from.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "handoff_from",
            });
        }
        if p.agent.is_some()
            || p.mode.is_some()
            || p.cwd.is_some()
            || p.workflow.is_some()
            || p.skill.is_some()
        {
            return Err(BridgeError::InvalidRequest {
                field: "agent/mode/cwd/workflow/skill (continue only accepts model/effort)",
            });
        }
        Ok(p)
    }

    /// FIX-7: the run_workflow form rejects per-agent overrides and session fork/handoff.
    pub fn from_mcp_args_for_workflow(v: &serde_json::Value) -> Result<Self, BridgeError> {
        let p = Self::from_mcp_args(v)?;
        if p.fork_from.is_some() {
            return Err(BridgeError::ForkRefused {
                reason: bridge_core::error::ForkRefusal::BackendUnsupported,
            });
        }
        if p.handoff_from.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "handoff_from",
            });
        }
        if p.agent.is_some() || p.model.is_some() || p.effort.is_some() || p.mode.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "agent/model/effort/mode (run_workflow ignores overrides)",
            });
        }
        if p.workflow.is_none() {
            return Err(BridgeError::InvalidRequest { field: "workflow" });
        }
        Ok(p)
    }

    /// From CLI flags, with `input` already read from `--input`.
    pub fn from_cli_flags(args: &[String], input: String) -> Result<Self, BridgeError> {
        let mut positionals = Vec::new();
        let mut context = None;
        let mut fork_from = None;
        let mut handoff_from = None;
        let mut agent = None;
        let mut model = None;
        let mut effort = None;
        let mut mode = None;
        let mut cwd = None;
        let mut run_workflow_shape = false;

        let mut idx = 0;
        while idx < args.len() {
            match args[idx].as_str() {
                "--context" => {
                    context = Some(cli_value(args, &mut idx, "context")?.to_string());
                }
                "--fork-from" => {
                    fork_from = Some(cli_value(args, &mut idx, "fork_from")?.to_string());
                }
                "--handoff-from" => {
                    handoff_from = Some(cli_value(args, &mut idx, "handoff_from")?.to_string());
                }
                "--agent" => {
                    agent = Some(cli_value(args, &mut idx, "agent")?.to_string());
                }
                "--model" => {
                    model = Some(cli_value(args, &mut idx, "model")?.to_string());
                }
                "--effort" => {
                    effort = Some(cli_value(args, &mut idx, "effort")?.to_string());
                }
                "--mode" => {
                    mode = Some(cli_value(args, &mut idx, "mode")?.to_string());
                }
                "--cwd" => {
                    cwd = Some(cli_value(args, &mut idx, "cwd")?.to_string());
                }
                "--session-cwd" => {
                    run_workflow_shape = true;
                    cwd = Some(cli_value(args, &mut idx, "cwd")?.to_string());
                }
                "--input" | "--url" | "--out" | "--config" => {
                    let _ = cli_value(args, &mut idx, "flags")?;
                }
                "--serve" => {
                    run_workflow_shape = true;
                    idx += 1;
                }
                other if other.starts_with("--") => {
                    return Err(BridgeError::InvalidRequest { field: "flags" });
                }
                other => {
                    positionals.push(other.to_string());
                    idx += 1;
                }
            }
        }

        if positionals.len() > 1 {
            return Err(BridgeError::InvalidRequest { field: "route" });
        }
        let route = positionals.into_iter().next();
        Ok(Self {
            workflow: run_workflow_shape.then(|| route.clone()).flatten(),
            skill: (!run_workflow_shape).then_some(route).flatten(),
            input,
            context: parse_context(context.as_deref())?,
            fork_from: parse_context_field(fork_from.as_deref(), "fork_from")?,
            handoff_from: parse_context_field(handoff_from.as_deref(), "handoff_from")?,
            agent: parse_agent(agent.as_deref())?,
            model,
            effort: parse_effort(effort.as_deref())?,
            mode,
            cwd,
        })
    }

    /// From A2A `message.metadata` `a2a-bridge.*` keys.
    pub fn from_a2a_metadata(
        md: &serde_json::Map<String, serde_json::Value>,
        input: String,
    ) -> Result<Self, BridgeError> {
        Ok(Self {
            workflow: None,
            skill: metadata_string(md, "a2a-bridge.skill").map(str::to_string),
            input,
            context: parse_context(metadata_string(md, "a2a-bridge.context"))?,
            fork_from: parse_metadata_context_field(md, "a2a-bridge.fork_from")?,
            handoff_from: parse_metadata_context_field(md, "a2a-bridge.handoff_from")?,
            agent: parse_agent(metadata_string(md, "a2a-bridge.agent"))?,
            model: metadata_string(md, "a2a-bridge.model").map(str::to_string),
            effort: parse_effort(metadata_string(md, "a2a-bridge.effort"))?,
            mode: metadata_string(md, "a2a-bridge.mode").map(str::to_string),
            cwd: metadata_string(md, "a2a-bridge.cwd").map(str::to_string),
        })
    }

    pub fn agent_override(&self) -> AgentOverride {
        AgentOverride {
            model: self.model.clone(),
            effort: self.effort,
            mode: self.mode.clone(),
        }
    }
}

/// Metadata key: the turn's silence cutoff, `"off"`, `"0"` or whole seconds.
pub const SILENCE_CUTOFF_SECS_KEY: &str = "a2a-bridge.silence_cutoff_secs";
/// Metadata key: the turn's work cutoff, `"off"`, `"0"` or whole seconds.
pub const WORK_CUTOFF_SECS_KEY: &str = "a2a-bridge.work_cutoff_secs";
/// Metadata key: `"true"` when an interactive client waits on the turn and dies with it.
pub const CLIENT_WATCHING_KEY: &str = "a2a-bridge.client_watching";

/// Per-request turn liveness from A2A `message.metadata`. Its own field, never part of
/// `AgentOverride`, so it reaches neither `effective_config` nor any identity. Which route
/// honours which knob is the caller's decision (`client_watching` only on unary `message/send`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestLivenessParams {
    pub silence: TurnLivenessValueV1,
    pub work_cutoff: TurnLivenessValueV1,
    pub client_watching: bool,
}

impl RequestLivenessParams {
    /// Absent keys inherit; a present key that is not a valid value is `InvalidRequest`.
    /// Every value is a JSON string: a number, boolean, null, array or object is refused.
    /// Durations are `"off"`, or whole seconds through the shared checked parser (`"0"` is
    /// off, at most 30 days); `client_watching` is `"true"` or `"false"`.
    pub fn from_a2a_metadata(
        md: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Self, BridgeError> {
        let value = |key: &str| md.and_then(|md| md.get(key));
        Ok(Self {
            silence: parse_liveness_value(value(SILENCE_CUTOFF_SECS_KEY), SILENCE_CUTOFF_SECS_KEY)?,
            work_cutoff: parse_liveness_value(value(WORK_CUTOFF_SECS_KEY), WORK_CUTOFF_SECS_KEY)?,
            client_watching: match value(CLIENT_WATCHING_KEY) {
                None => false,
                Some(serde_json::Value::String(raw)) if raw == "true" => true,
                Some(serde_json::Value::String(raw)) if raw == "false" => false,
                Some(_) => {
                    return Err(BridgeError::InvalidRequest {
                        field: CLIENT_WATCHING_KEY,
                    })
                }
            },
        })
    }
}

fn parse_liveness_value(
    value: Option<&serde_json::Value>,
    field: &'static str,
) -> Result<TurnLivenessValueV1, BridgeError> {
    let secs = match value {
        None => return Ok(TurnLivenessValueV1::Inherit),
        Some(serde_json::Value::String(raw)) if raw == "off" => {
            return Ok(TurnLivenessValueV1::Off)
        }
        Some(serde_json::Value::String(raw))
            if !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            raw.parse::<u64>().ok()
        }
        Some(_) => None,
    }
    .ok_or(BridgeError::InvalidRequest { field })?;
    match parse_liveness_secs_v1(secs).map_err(|_| BridgeError::InvalidRequest { field })? {
        LivenessOverrideV1::Off => Ok(TurnLivenessValueV1::Off),
        LivenessOverrideV1::Ms(ms) => Ok(TurnLivenessValueV1::Ms(ms)),
    }
}

impl OpParams {
    /// FIX-9/PFIX-N: shape-validate cwd and enforce the configured root.
    pub fn validate_cwd(
        &self,
        root: Option<&SessionCwd>,
    ) -> Result<Option<SessionCwd>, BridgeError> {
        let Some(raw) = &self.cwd else {
            return Ok(None);
        };
        validate_cwd_str(raw, root, "cwd").map(Some)
    }
}

pub fn validate_cwd_str(
    s: &str,
    root: Option<&SessionCwd>,
    field: &'static str,
) -> Result<SessionCwd, BridgeError> {
    let cwd = SessionCwd::parse(s).map_err(|_| BridgeError::InvalidRequest { field })?;
    if let Some(root) = root {
        if !cwd.is_under(root) {
            return Err(BridgeError::InvalidRequest { field });
        }
    }
    Ok(cwd)
}

fn string_field<'a>(v: &'a serde_json::Value, field: &str) -> Option<&'a str> {
    v.get(field).and_then(|x| x.as_str())
}

fn optional_string_field<'a>(
    v: &'a serde_json::Value,
    field: &'static str,
) -> Result<Option<&'a str>, BridgeError> {
    match v.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(raw)) => Ok(Some(raw.as_str())),
        Some(_) => Err(BridgeError::InvalidRequest { field }),
    }
}

fn parse_optional_context_field(
    v: &serde_json::Value,
    field: &'static str,
) -> Result<Option<ContextId>, BridgeError> {
    match v.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(raw)) => ContextId::parse(raw)
            .map(Some)
            .map_err(|_| BridgeError::InvalidRequest { field }),
        Some(_) => Err(BridgeError::InvalidRequest { field }),
    }
}

fn parse_non_null_optional_context_field(
    v: &serde_json::Value,
    field: &'static str,
) -> Result<Option<ContextId>, BridgeError> {
    match v.get(field) {
        None => Ok(None),
        Some(serde_json::Value::String(raw)) => ContextId::parse(raw)
            .map(Some)
            .map_err(|_| BridgeError::InvalidRequest { field }),
        Some(_) => Err(BridgeError::InvalidRequest { field }),
    }
}

fn parse_metadata_context_field(
    md: &serde_json::Map<String, serde_json::Value>,
    key: &'static str,
) -> Result<Option<ContextId>, BridgeError> {
    match md.get(key) {
        None => Ok(None),
        Some(serde_json::Value::String(raw)) => ContextId::parse(raw)
            .map(Some)
            .map_err(|_| BridgeError::InvalidRequest { field: key }),
        Some(_) => Err(BridgeError::InvalidRequest { field: key }),
    }
}

fn parse_inject_mode(v: &serde_json::Value) -> Result<InjectMode, BridgeError> {
    if v.get("append").and_then(|x| x.as_bool()).unwrap_or(false) {
        return Ok(InjectMode::AppendNextTurn);
    }
    let Some(mode) = v.get("mode") else {
        return Ok(InjectMode::PrependNextTurn);
    };
    serde_json::from_value::<InjectMode>(mode.clone())
        .map_err(|_| BridgeError::InvalidRequest { field: "mode" })
}

fn metadata_string<'a>(
    md: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    md.get(key).and_then(|v| v.as_str())
}

fn parse_context(raw: Option<&str>) -> Result<Option<ContextId>, BridgeError> {
    parse_context_field(raw, "context")
}

fn parse_context_field(
    raw: Option<&str>,
    field: &'static str,
) -> Result<Option<ContextId>, BridgeError> {
    raw.map(ContextId::parse)
        .transpose()
        .map_err(|_| BridgeError::InvalidRequest { field })
}

fn parse_agent(raw: Option<&str>) -> Result<Option<AgentId>, BridgeError> {
    raw.map(AgentId::parse)
        .transpose()
        .map_err(|_| BridgeError::InvalidRequest { field: "agent" })
}

fn parse_effort(raw: Option<&str>) -> Result<Option<Effort>, BridgeError> {
    raw.map(str::parse)
        .transpose()
        .map_err(|_| BridgeError::InvalidRequest { field: "effort" })
}

fn cli_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    field: &'static str,
) -> Result<&'a str, BridgeError> {
    *idx += 1;
    let value = args
        .get(*idx)
        .ok_or(BridgeError::InvalidRequest { field })?;
    *idx += 1;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(input: &str) -> OpParams {
        OpParams {
            workflow: None,
            skill: None,
            input: input.to_string(),
            context: None,
            fork_from: None,
            handoff_from: None,
            agent: None,
            model: None,
            effort: None,
            mode: None,
            cwd: None,
        }
    }

    #[test]
    fn from_mcp_args_lowers_to_override() {
        let v = serde_json::json!({"input":"hi","agent":"codex","model":"gpt-5.5","effort":"high"});
        let p = OpParams::from_mcp_args(&v).unwrap();
        assert_eq!(p.input, "hi");
        assert_eq!(p.agent.as_ref().map(|a| a.as_str()), Some("codex"));
        let ov = p.agent_override();
        assert_eq!(ov.model.as_deref(), Some("gpt-5.5"));
        assert!(matches!(ov.effort, Some(Effort::High)));
    }

    #[test]
    fn from_mcp_args_missing_input_is_invalid() {
        assert!(matches!(
            OpParams::from_mcp_args(&serde_json::json!({})),
            Err(BridgeError::InvalidRequest { field }) if field == "input"
        ));
    }

    #[test]
    fn run_workflow_variant_rejects_agent_overrides() {
        let v = serde_json::json!({"workflow":"code-review","input":"x","effort":"high"});
        assert!(matches!(
            OpParams::from_mcp_args_for_workflow(&v),
            Err(BridgeError::InvalidRequest { .. })
        ));

        let ok = serde_json::json!({"workflow":"code-review","input":"x"});
        assert!(OpParams::from_mcp_args_for_workflow(&ok).is_ok());
    }

    #[test]
    fn mcp_fork_handoff_and_continue_arg_validation() {
        let ok_fork = serde_json::json!({"input":"hi","fork_from":"ctx-src"});
        let p = OpParams::from_mcp_args(&ok_fork).unwrap();
        assert_eq!(p.fork_from.as_ref().map(ContextId::as_str), Some("ctx-src"));
        assert!(p.handoff_from.is_none());

        let ok_handoff = serde_json::json!({"input":"hi","handoff_from":"ctx-src","context":"ctx-dst","agent":"target"});
        let p = OpParams::from_mcp_args(&ok_handoff).unwrap();
        assert!(p.fork_from.is_none());
        assert_eq!(
            p.handoff_from.as_ref().map(ContextId::as_str),
            Some("ctx-src")
        );

        for bad in [
            serde_json::json!({"input":"hi","fork_from":null}),
            serde_json::json!({"input":"hi","fork_from":123}),
            serde_json::json!({"input":"hi","fork_from":""}),
            serde_json::json!({"input":"hi","handoff_from":null}),
            serde_json::json!({"input":"hi","handoff_from":true}),
            serde_json::json!({"input":"hi","handoff_from":""}),
            serde_json::json!({"input":"hi","context":42}),
            serde_json::json!({"input":"hi","agent":123}),
            serde_json::json!({"input":"hi","model":123}),
            serde_json::json!({"input":"hi","effort":true}),
            serde_json::json!({"input":"hi","mode":123}),
            serde_json::json!({"input":"hi","cwd":123}),
            serde_json::json!({"input":"hi","workflow":123}),
            serde_json::json!({"input":"hi","skill":123}),
        ] {
            assert!(
                matches!(
                    OpParams::from_mcp_args(&bad),
                    Err(BridgeError::InvalidRequest { .. })
                ),
                "must reject {bad}"
            );
        }

        let cont_ok = serde_json::json!({"input":"next","context":"ctx-1","model":"m2","effort":"high","workflow":null});
        assert!(OpParams::from_mcp_args_for_continue(&cont_ok).is_ok());
        for bad in [
            serde_json::json!({"input":"next","context":"ctx-1","agent":"codex"}),
            serde_json::json!({"input":"next","context":"ctx-1","mode":"read-only"}),
            serde_json::json!({"input":"next","context":"ctx-1","cwd":"/tmp/repo"}),
            serde_json::json!({"input":"next","context":"ctx-1","fork_from":"ctx-0"}),
            serde_json::json!({"input":"next","context":"ctx-1","fork_from":null}),
            serde_json::json!({"input":"next","context":"ctx-1","handoff_from":"ctx-0"}),
            serde_json::json!({"input":"next","context":"ctx-1","handoff_from":null}),
            serde_json::json!({"input":"next","context":"ctx-1","agent":123}),
            serde_json::json!({"input":"next","context":"ctx-1","model":123}),
            serde_json::json!({"input":"next","context":"ctx-1","effort":true}),
        ] {
            assert!(
                matches!(
                    OpParams::from_mcp_args_for_continue(&bad),
                    Err(BridgeError::InvalidRequest { .. })
                ),
                "continue must reject {bad}"
            );
        }

        assert!(matches!(
            OpParams::from_mcp_args_for_workflow(
                &serde_json::json!({"workflow":"code-review","input":"x","fork_from":"ctx-0"})
            ),
            Err(BridgeError::ForkRefused {
                reason: bridge_core::error::ForkRefusal::BackendUnsupported
            })
        ));
        assert!(matches!(
            OpParams::from_mcp_args_for_workflow(
                &serde_json::json!({"workflow":"code-review","input":"x","handoff_from":"ctx-0"})
            ),
            Err(BridgeError::InvalidRequest {
                field: "handoff_from"
            })
        ));
    }

    #[test]
    fn validate_cwd_uses_is_under() {
        let root = SessionCwd::parse("/Users/x/code").unwrap();
        let inside = OpParams {
            cwd: Some("/Users/x/code/repo".into()),
            ..base("hi")
        };
        assert!(inside.validate_cwd(Some(&root)).unwrap().is_some());
        let outside = OpParams {
            cwd: Some("/etc".into()),
            ..base("hi")
        };
        assert!(matches!(
            outside.validate_cwd(Some(&root)),
            Err(BridgeError::InvalidRequest { field }) if field == "cwd"
        ));
        assert!(inside.validate_cwd(None).unwrap().is_some());
    }

    #[test]
    fn from_cli_flags_mirrors_submit_flags() {
        let args = vec![
            "code-review".to_string(),
            "--context".to_string(),
            "ctx-1".to_string(),
            "--agent".to_string(),
            "codex".to_string(),
            "--model".to_string(),
            "gpt-5.5".to_string(),
            "--effort".to_string(),
            "xhigh".to_string(),
            "--mode".to_string(),
            "read-only".to_string(),
            "--cwd".to_string(),
            "/repo".to_string(),
        ];
        let p = OpParams::from_cli_flags(&args, "hello".to_string()).unwrap();
        assert_eq!(p.input, "hello");
        assert_eq!(p.skill.as_deref(), Some("code-review"));
        assert_eq!(p.context.as_ref().map(|c| c.as_str()), Some("ctx-1"));
        assert_eq!(p.agent.as_ref().map(|a| a.as_str()), Some("codex"));
        assert_eq!(p.model.as_deref(), Some("gpt-5.5"));
        assert!(matches!(p.effort, Some(Effort::Xhigh)));
        assert_eq!(p.mode.as_deref(), Some("read-only"));
        assert_eq!(p.cwd.as_deref(), Some("/repo"));
    }

    #[test]
    fn from_a2a_metadata_mirrors_existing_keys() {
        let md = serde_json::json!({
            "a2a-bridge.skill": "delegate",
            "a2a-bridge.context": "ctx-2",
            "a2a-bridge.agent": "kiro",
            "a2a-bridge.effort": "medium",
            "a2a-bridge.cwd": "/work/repo"
        });
        let md = md.as_object().unwrap();
        let p = OpParams::from_a2a_metadata(md, "go".to_string()).unwrap();
        assert_eq!(p.input, "go");
        assert_eq!(p.skill.as_deref(), Some("delegate"));
        assert_eq!(p.context.as_ref().map(|c| c.as_str()), Some("ctx-2"));
        assert_eq!(p.agent.as_ref().map(|a| a.as_str()), Some("kiro"));
        assert!(matches!(p.effort, Some(Effort::Medium)));
        assert_eq!(p.cwd.as_deref(), Some("/work/repo"));

        for key in ["a2a-bridge.fork_from", "a2a-bridge.handoff_from"] {
            for bad in [serde_json::Value::Null, serde_json::json!(123)] {
                let mut md = serde_json::Map::new();
                md.insert(key.to_owned(), bad);
                assert!(matches!(
                    OpParams::from_a2a_metadata(&md, "go".into()),
                    Err(BridgeError::InvalidRequest { field }) if field == key
                ));
            }
        }
    }

    fn liveness(md: serde_json::Value) -> Result<RequestLivenessParams, BridgeError> {
        RequestLivenessParams::from_a2a_metadata(md.as_object())
    }

    /// I3: per-request liveness metadata, through the shared checked parser.
    #[test]
    fn request_liveness_metadata_parses_off_zero_and_seconds_and_refuses_the_rest() {
        assert_eq!(
            liveness(serde_json::json!({})).unwrap(),
            RequestLivenessParams::default()
        );
        assert_eq!(
            RequestLivenessParams::from_a2a_metadata(None).unwrap(),
            RequestLivenessParams::default()
        );
        let parsed = liveness(serde_json::json!({
            "a2a-bridge.silence_cutoff_secs": "off",
            "a2a-bridge.work_cutoff_secs": "600",
            "a2a-bridge.client_watching": "true"
        }))
        .unwrap();
        assert_eq!(parsed.silence, TurnLivenessValueV1::Off);
        assert_eq!(parsed.work_cutoff, TurnLivenessValueV1::Ms(600_000));
        assert!(parsed.client_watching);
        assert_eq!(
            liveness(serde_json::json!({"a2a-bridge.silence_cutoff_secs": "0"}))
                .unwrap()
                .silence,
            TurnLivenessValueV1::Off
        );
        assert_eq!(
            liveness(serde_json::json!({"a2a-bridge.work_cutoff_secs": "2592000"}))
                .unwrap()
                .work_cutoff,
            TurnLivenessValueV1::Ms(2_592_000_000)
        );
        assert!(
            !liveness(serde_json::json!({"a2a-bridge.client_watching": "false"}))
                .unwrap()
                .client_watching
        );

        for (key, value) in [
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!("abc")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!("")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!("-5")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!("1.5")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!("+5")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!(" 5")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!("OFF")),
            ("a2a-bridge.silence_cutoff_secs", serde_json::json!(true)),
            ("a2a-bridge.work_cutoff_secs", serde_json::json!("2592001")),
            (
                "a2a-bridge.work_cutoff_secs",
                serde_json::json!(u64::MAX.to_string()),
            ),
            ("a2a-bridge.work_cutoff_secs", serde_json::json!(-1)),
            ("a2a-bridge.client_watching", serde_json::json!("yes")),
            ("a2a-bridge.client_watching", serde_json::json!(1)),
        ] {
            let mut md = serde_json::Map::new();
            md.insert(key.to_owned(), value.clone());
            assert!(
                matches!(
                    RequestLivenessParams::from_a2a_metadata(Some(&md)),
                    Err(BridgeError::InvalidRequest { field }) if field == key
                ),
                "{key} = {value} must be refused"
            );
        }
    }

    /// I3 review round 2: every value is a JSON string. A native number (zero included, which
    /// would otherwise turn a cutoff off), boolean, null, array or object is `InvalidRequest`
    /// for each of the three keys, never coerced.
    #[test]
    fn request_liveness_metadata_refuses_every_non_string_value() {
        for key in [
            SILENCE_CUTOFF_SECS_KEY,
            WORK_CUTOFF_SECS_KEY,
            CLIENT_WATCHING_KEY,
        ] {
            for value in [
                serde_json::json!(0),
                serde_json::json!(600),
                serde_json::json!(2_592_000),
                serde_json::json!(1),
                serde_json::json!(true),
                serde_json::json!(false),
                serde_json::Value::Null,
                serde_json::json!(["600"]),
                serde_json::json!({ "secs": "600" }),
            ] {
                let mut md = serde_json::Map::new();
                md.insert(key.to_owned(), value.clone());
                assert!(
                    matches!(
                        RequestLivenessParams::from_a2a_metadata(Some(&md)),
                        Err(BridgeError::InvalidRequest { field }) if field == key
                    ),
                    "{key} = {value} must be refused"
                );
            }
        }
    }

    #[test]
    fn inject_params_defaults_prepend() {
        let p = InjectParams::from_mcp_args(&serde_json::json!({
            "context": "ctx-inject",
            "text": "remember this"
        }))
        .unwrap();
        assert_eq!(p.context.as_str(), "ctx-inject");
        assert_eq!(p.text, "remember this");
        assert_eq!(p.mode, bridge_core::domain::InjectMode::PrependNextTurn);
        assert_eq!(p.dedupe_key, None);
    }

    #[test]
    fn inject_params_append_flag() {
        let p = InjectParams::from_mcp_args(&serde_json::json!({
            "context": "ctx-inject",
            "text": "later",
            "append": true,
            "dedupeKey": "k1"
        }))
        .unwrap();
        assert_eq!(p.mode, bridge_core::domain::InjectMode::AppendNextTurn);
        assert_eq!(p.dedupe_key.as_deref(), Some("k1"));
    }

    #[test]
    fn permit_params_parses_each_decision() {
        let base = |decision: serde_json::Value| {
            PermitParams::from_mcp_args(&serde_json::json!({
                "context": "ctx-permit",
                "generation": 7,
                "op": "turn-7",
                "requestId": "req-7",
                "decision": decision
            }))
            .unwrap()
        };

        assert!(matches!(
            base(serde_json::json!({"decision":"approve","optionId":"approved"})).decision,
            bridge_core::domain::PermitDecision::Approve { option_id: Some(ref id) }
                if id == "approved"
        ));
        assert!(matches!(
            base(serde_json::json!({"decision":"deny","optionId":"abort","reason":"no"})).decision,
            bridge_core::domain::PermitDecision::Deny {
                option_id: Some(ref id),
                reason: Some(ref reason)
            } if id == "abort" && reason == "no"
        ));
        assert!(matches!(
            base(serde_json::json!({"decision":"modify","optionId":"approved-execpolicy-amendment"})).decision,
            bridge_core::domain::PermitDecision::Modify { ref option_id, note: None }
                if option_id == "approved-execpolicy-amendment"
        ));
        assert!(matches!(
            base(serde_json::json!({"decision":"escalate","reason":"ask operator"})).decision,
            bridge_core::domain::PermitDecision::Escalate { reason: Some(ref reason) }
                if reason == "ask operator"
        ));
    }
}
