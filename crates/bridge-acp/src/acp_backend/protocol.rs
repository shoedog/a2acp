use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefixAttestationTransport {
    #[default]
    Unsupported,
    PackagedCodexAcpAttested,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PrefixCapabilitiesRequest {}

impl JsonRpcMessage for PrefixCapabilitiesRequest {
    fn matches_method(method: &str) -> bool {
        method == ATTESTED_PREFIX_CAPABILITIES_METHOD
    }

    fn method(&self) -> &str {
        ATTESTED_PREFIX_CAPABILITIES_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(ATTESTED_PREFIX_CAPABILITIES_METHOD, self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_CAPABILITIES_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for PrefixCapabilitiesRequest {
    type Response = PrefixCapabilitiesResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PrefixCapabilitiesResponse {
    pub(super) protocol_version: u64,
    pub(super) issuer_id: String,
}

impl JsonRpcResponse for PrefixCapabilitiesResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_CAPABILITIES_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PrefixBeginTurnRequest {
    pub(super) schema_version: u64,
    pub(super) session_id: String,
    pub(super) turn_id: String,
    pub(super) enabled: bool,
    pub(super) marker_nonce: String,
}

impl JsonRpcMessage for PrefixBeginTurnRequest {
    fn matches_method(method: &str) -> bool {
        method == ATTESTED_PREFIX_BEGIN_TURN_METHOD
    }

    fn method(&self) -> &str {
        ATTESTED_PREFIX_BEGIN_TURN_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(ATTESTED_PREFIX_BEGIN_TURN_METHOD, self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_BEGIN_TURN_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for PrefixBeginTurnRequest {
    type Response = PrefixBeginTurnResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(super) struct PrefixBeginTurnResponse {
    pub(super) schema_version: u64,
    pub(super) turn_id: String,
    pub(super) accepted: bool,
}

impl JsonRpcResponse for PrefixBeginTurnResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_BEGIN_TURN_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EvidenceAwarePromptRequest {
    #[serde(flatten)]
    pub(super) prompt: PromptRequest,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub(super) meta: Option<std::collections::BTreeMap<String, TurnEvidenceBinding>>,
}

impl EvidenceAwarePromptRequest {
    pub(super) fn new(prompt: PromptRequest, binding: Option<TurnEvidenceBinding>) -> Self {
        let meta = binding.map(|binding| {
            std::collections::BTreeMap::from([(TURN_EVIDENCE_META_KEY.to_string(), binding)])
        });
        Self { prompt, meta }
    }
}

impl JsonRpcMessage for EvidenceAwarePromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new("session/prompt", self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != "session/prompt" {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

/// Minimum headroom reserved before a fork's outer deadline so best-effort
/// session naming (`session/set_title` or `/rename`) never starves publication
/// of an otherwise ready fork.
pub(super) const FORK_RENAME_PUBLICATION_HEADROOM: std::time::Duration =
    std::time::Duration::from_millis(50);

pub(super) struct MintRenamePlan {
    pub(super) bound: Duration,
    pub(super) fork_cutoff: Option<tokio::time::Instant>,
    pub(super) use_set_title: bool,
}

pub(super) fn deserialize_tolerant_usage<'de, D>(
    deserializer: D,
) -> Result<Option<agent_client_protocol::v1::schema::Usage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

#[doc(hidden)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAwarePromptResponse {
    #[serde(flatten)]
    pub prompt: PromptResponse,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_tolerant_usage"
    )]
    pub usage: Option<agent_client_protocol::v1::schema::Usage>,
}

impl UsageAwarePromptResponse {
    pub fn new(stop_reason: StopReason) -> Self {
        Self {
            prompt: PromptResponse::new(stop_reason),
            usage: None,
        }
    }

    pub fn usage(mut self, usage: agent_client_protocol::v1::schema::Usage) -> Self {
        self.usage = Some(usage);
        self
    }
}

impl JsonRpcResponse for UsageAwarePromptResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != "session/prompt" {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[doc(hidden)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UsageAwarePromptRequest(pub PromptRequest);

impl JsonRpcMessage for UsageAwarePromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new("session/prompt", &self.0)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != "session/prompt" {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params).map(Self)
    }
}

impl JsonRpcRequest for UsageAwarePromptRequest {
    type Response = UsageAwarePromptResponse;
}

impl JsonRpcRequest for EvidenceAwarePromptRequest {
    type Response = UsageAwarePromptResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ModelAwareNewSessionRequest(pub(super) NewSessionRequest);

impl ModelAwareNewSessionRequest {
    pub(super) fn new(inner: NewSessionRequest) -> Self {
        Self(inner)
    }
}

impl JsonRpcMessage for ModelAwareNewSessionRequest {
    fn matches_method(method: &str) -> bool {
        method == SESSION_NEW_METHOD
    }

    fn method(&self) -> &str {
        SESSION_NEW_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_NEW_METHOD, &self.0)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_NEW_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params).map(Self)
    }
}

impl JsonRpcRequest for ModelAwareNewSessionRequest {
    type Response = ModelAwareNewSessionResponse;
}

/// `session/fork`, answered with the same model-aware shape as `session/new`: the adapters return
/// the forked session's `models` alongside the stable `modes`/`configOptions`, and the mint's
/// configuration steps read all three.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ModelAwareForkSessionRequest(pub(super) ForkSessionRequest);

impl JsonRpcMessage for ModelAwareForkSessionRequest {
    fn matches_method(method: &str) -> bool {
        method == SESSION_FORK_METHOD
    }

    fn method(&self) -> &str {
        SESSION_FORK_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_FORK_METHOD, &self.0)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_FORK_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params).map(Self)
    }
}

impl JsonRpcRequest for ModelAwareForkSessionRequest {
    type Response = ModelAwareNewSessionResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct ModelAwareNewSessionResponse {
    pub(super) session_id: AgentSessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) modes: Option<SessionModeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) config_options: Option<Vec<SessionConfigOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) models: Option<SessionModelState>,
}

#[cfg(test)]
impl ModelAwareNewSessionResponse {
    pub(super) fn new(session_id: impl Into<AgentSessionId>) -> Self {
        Self {
            session_id: session_id.into(),
            modes: None,
            config_options: None,
            models: None,
        }
    }

    pub(super) fn modes(mut self, modes: Option<SessionModeState>) -> Self {
        self.modes = modes;
        self
    }

    pub(super) fn config_options(mut self, config_options: Vec<SessionConfigOption>) -> Self {
        self.config_options = Some(config_options);
        self
    }

    pub(super) fn models(mut self, models: Option<SessionModelState>) -> Self {
        self.models = models;
        self
    }
}

impl JsonRpcResponse for ModelAwareNewSessionResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_NEW_METHOD && method != SESSION_FORK_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionModelState {
    #[serde(default)]
    pub(super) current_model_id: String,
    #[serde(default)]
    pub(super) available_models: Vec<SessionModel>,
}

impl SessionModelState {
    #[cfg(test)]
    pub(super) fn new(current_model_id: impl Into<String>, model_ids: Vec<String>) -> Self {
        Self {
            current_model_id: current_model_id.into(),
            available_models: model_ids.into_iter().map(SessionModel::new).collect(),
        }
    }

    pub(super) fn values(&self) -> Vec<String> {
        self.available_models
            .iter()
            .map(|model| model.model_id.clone())
            .collect()
    }

    pub(super) fn supports_effort_suffix(&self) -> bool {
        self.available_models
            .iter()
            .any(|model| model_id_effort(&model.model_id).is_some())
    }

    pub(super) fn with_current(mut self, current_model_id: impl Into<String>) -> Self {
        self.current_model_id = current_model_id.into();
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionModel {
    pub(super) model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
}

#[cfg(test)]
impl SessionModel {
    pub(super) fn new(model_id: impl Into<String>) -> Self {
        let model_id = model_id.into();
        Self {
            name: Some(model_id.clone()),
            model_id,
            description: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetSessionModelRequest {
    pub(super) session_id: AgentSessionId,
    pub(super) model_id: String,
}

impl SetSessionModelRequest {
    pub(super) fn new(session_id: AgentSessionId, model_id: impl Into<String>) -> Self {
        Self {
            session_id,
            model_id: model_id.into(),
        }
    }
}

impl JsonRpcMessage for SetSessionModelRequest {
    fn matches_method(method: &str) -> bool {
        method == SESSION_SET_MODEL_METHOD
    }

    fn method(&self) -> &str {
        SESSION_SET_MODEL_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_SET_MODEL_METHOD, self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_SET_MODEL_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for SetSessionModelRequest {
    type Response = SetSessionModelResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SetSessionModelResponse {}

#[cfg(test)]
impl SetSessionModelResponse {
    pub(super) fn new() -> Self {
        Self {}
    }
}

impl JsonRpcResponse for SetSessionModelResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_SET_MODEL_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}
