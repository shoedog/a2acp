// session_fork.rs — ACP `session/fork` through the real `AcpBackend`.
//
// The fake adapter below speaks the real JSON-RPC shape: its `session/fork` handler is the SDK's typed
// `ForkSessionRequest`, so a request the backend got wrong on the wire would not reach it.

use agent_client_protocol::{
    schema::ProtocolVersion,
    v1::{schema::*, ConnectionTo, Responder},
    Agent, Channel, Client,
};
use bridge_acp::acp_backend::{AcpBackend, AcpConfig, ContainerReap};
use bridge_core::{
    domain::{EffectiveConfig, Part, SessionSpec},
    error::{BridgeError, ForkRefusal},
    ids::SessionId,
    ports::AgentBackend,
    session_cwd::SessionCwd,
};
use futures::StreamExt;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;

/// What the fake adapter saw, in wire order.
struct Fake {
    advertise_fork: bool,
    log: Mutex<Vec<String>>,
    fork_params: Mutex<Vec<serde_json::Value>>,
    prompt_sessions: Mutex<Vec<String>>,
    /// Session id -> (model, mode) the adapter currently holds for it.
    state: Mutex<HashMap<String, (String, String)>>,
    gated: std::sync::atomic::AtomicBool,
    gate: Semaphore,
    /// How many of the next `session/fork` requests the adapter receives and never answers.
    silent_forks: std::sync::atomic::AtomicUsize,
    /// How long the adapter takes to answer each `session/fork`, in milliseconds.
    fork_delay_ms: std::sync::atomic::AtomicU64,
    /// Advertise `session/close` at `initialize`.
    advertise_close: bool,
    /// Advertise `session/set_title` at `initialize`.
    advertise_title: bool,
    /// Park `session/set_title` responders without answering.
    hang_title: std::sync::atomic::AtomicBool,
    /// `(session_id, title)` pairs observed via `session/set_title`.
    set_titles: Mutex<Vec<(String, String)>>,
    /// The next request of this kind (`"mode"`, `"model"` or `"effort"`) the adapter receives and
    /// never answers; one-shot.
    held_config: Mutex<Option<&'static str>>,
}

impl Fake {
    fn new(advertise_fork: bool) -> Self {
        Self {
            advertise_fork,
            log: Mutex::default(),
            fork_params: Mutex::default(),
            prompt_sessions: Mutex::default(),
            state: Mutex::default(),
            gated: std::sync::atomic::AtomicBool::new(false),
            gate: Semaphore::new(0),
            silent_forks: std::sync::atomic::AtomicUsize::new(0),
            fork_delay_ms: std::sync::atomic::AtomicU64::new(0),
            advertise_close: false,
            advertise_title: false,
            hang_title: std::sync::atomic::AtomicBool::new(false),
            set_titles: Mutex::default(),
            held_config: Mutex::new(None),
        }
    }
    /// Whether this request is the one `held_config` names; taking it makes the hold one-shot.
    fn hold(&self, kind: &str) -> bool {
        let mut held = self.held_config.lock().unwrap();
        if *held == Some(kind) {
            *held = None;
            return true;
        }
        false
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
    fn entries(&self, prefix: &str) -> Vec<String> {
        self.log()
            .into_iter()
            .filter(|entry| entry.starts_with(prefix))
            .collect()
    }
    fn gate_prompts(&self) {
        self.gated.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn release_prompts(&self, n: usize) {
        self.gate.add_permits(n);
    }
}

/// Keep `responder` open without answering, off the connection's handler.
fn hold_open<T: agent_client_protocol::JsonRpcResponse + Send + 'static>(
    cx: &ConnectionTo<Client>,
    responder: Responder<T>,
) -> Result<(), agent_client_protocol::Error> {
    cx.spawn(async move {
        let _unanswered = responder;
        std::future::pending::<()>().await;
        Ok(())
    })
}

fn options(model: &str) -> serde_json::Value {
    json!([{
        "id": "model", "name": "model", "category": "model", "type": "select",
        "currentValue": model,
        "options": [{"value": "model", "name": "model"}, {"value": "good", "name": "good"}]
    }, {
        "id": "effort", "name": "effort", "category": "thought_level", "type": "select",
        "currentValue": "high",
        "options": [{"value": "low", "name": "low"}, {"value": "high", "name": "high"}]
    }])
}

fn modes(mode: &str) -> serde_json::Value {
    json!({"currentModeId": mode,
           "availableModes": [{"id": "code", "name": "Code"}, {"id": "ask", "name": "Ask"}]})
}

async fn connect(fake: Fake) -> (Arc<Fake>, Arc<AcpBackend>) {
    connect_with(fake, AcpConfig::default()).await
}

async fn connect_with(fake: Fake, config: AcpConfig) -> (Arc<Fake>, Arc<AcpBackend>) {
    let rec = Arc::new(fake);
    let (client, agent) = Channel::duplex();
    let (init, new, fork, mode, config_option, prompt, cancel, close, title) = (
        rec.clone(),
        rec.clone(),
        rec.clone(),
        rec.clone(),
        rec.clone(),
        rec.clone(),
        rec.clone(),
        rec.clone(),
        rec.clone(),
    );
    tokio::spawn(async move {
        Agent
            .v1()
            .name("fork-agent")
            .on_receive_request(
                move |_: InitializeRequest, r: Responder<InitializeResponse>, _| {
                    let rec = init.clone();
                    async move {
                        let mut caps = AgentCapabilities::new();
                        let mut session_caps = SessionCapabilities::new();
                        if rec.advertise_fork {
                            session_caps = session_caps.fork(SessionForkCapabilities::new());
                        }
                        if rec.advertise_close {
                            session_caps = session_caps.close(SessionCloseCapabilities::new());
                        }
                        if rec.advertise_title {
                            session_caps = session_caps.title(SessionTitleCapabilities::new());
                        }
                        if rec.advertise_fork || rec.advertise_close || rec.advertise_title {
                            caps = caps.session_capabilities(session_caps);
                        }
                        r.respond(InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(caps))?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |req: SetSessionTitleRequest,
                      r: Responder<SetSessionTitleResponse>,
                      cx: ConnectionTo<Client>| {
                    let rec = title.clone();
                    async move {
                        let id = req.session_id.0.to_string();
                        rec.log.lock().unwrap().push(format!("set_title:{id}"));
                        rec.set_titles
                            .lock()
                            .unwrap()
                            .push((id, req.title.clone()));
                        if rec.hang_title.load(std::sync::atomic::Ordering::SeqCst) {
                            hold_open(&cx, r)?;
                        } else {
                            r.respond(SetSessionTitleResponse::new(req.title))?;
                        }
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |_: NewSessionRequest, r: Responder<NewSessionResponse>, _| {
                    let rec = new.clone();
                    async move {
                        let mut state = rec.state.lock().unwrap();
                        let id = format!("mint-{}", rec.entries("new").len());
                        rec.log.lock().unwrap().push(format!("new:{id}"));
                        state.insert(id.clone(), ("model".into(), "code".into()));
                        let response: NewSessionResponse = serde_json::from_value(json!({
                            "sessionId": id, "configOptions": options("model"), "modes": modes("code")
                        }))
                        .unwrap();
                        r.respond(response)?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |req: ForkSessionRequest,
                      r: Responder<ForkSessionResponse>,
                      cx: ConnectionTo<Client>| {
                    let rec = fork.clone();
                    async move {
                        rec.fork_params
                            .lock()
                            .unwrap()
                            .push(serde_json::to_value(&req).unwrap());
                        let silent = rec.silent_forks.fetch_update(
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                            |n| n.checked_sub(1),
                        );
                        if silent.is_ok() {
                            // Hold the responder open without answering, off the connection's handler.
                            cx.spawn(async move {
                                let _unanswered = r;
                                std::future::pending::<()>().await;
                                Ok(())
                            })?;
                            return Ok(());
                        }
                        let mut state = rec.state.lock().unwrap();
                        let source = req.session_id.0.to_string();
                        let Some(held) = state.get(&source).cloned() else {
                            r.respond_with_internal_error("unknown source session")?;
                            return Ok(());
                        };
                        let id = format!("fork-{}", rec.entries("fork").len());
                        rec.log.lock().unwrap().push(format!("fork:{source}->{id}"));
                        // A fork starts like a resumed session: with the model and mode the source holds.
                        let response: ForkSessionResponse = serde_json::from_value(json!({
                            "sessionId": id, "configOptions": options(&held.0), "modes": modes(&held.1)
                        }))
                        .unwrap();
                        state.insert(id, held);
                        let delay = rec.fork_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
                        if delay > 0 {
                            // A slow but healthy adapter: answer later, off the connection's handler.
                            cx.spawn(async move {
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                                r.respond(response)
                            })?;
                            return Ok(());
                        }
                        r.respond(response)?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |req: SetSessionModeRequest,
                      r: Responder<SetSessionModeResponse>,
                      cx: ConnectionTo<Client>| {
                    let rec = mode.clone();
                    async move {
                        let id = req.session_id.0.to_string();
                        rec.log
                            .lock()
                            .unwrap()
                            .push(format!("set_mode:{id}:{}", req.mode_id.0));
                        if rec.hold("mode") {
                            hold_open(&cx, r)?;
                            return Ok(());
                        }
                        rec.state.lock().unwrap().get_mut(&id).unwrap().1 = req.mode_id.0.to_string();
                        r.respond(SetSessionModeResponse::new())?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |req: SetSessionConfigOptionRequest,
                      r: Responder<SetSessionConfigOptionResponse>,
                      cx: ConnectionTo<Client>| {
                    let rec = config_option.clone();
                    async move {
                        let id = req.session_id.0.to_string();
                        let value_str = match &req.value {
                            SessionConfigOptionValue::ValueId { value } => value.0.to_string(),
                            SessionConfigOptionValue::Boolean { value } => value.to_string(),
                            other => panic!("unexpected config option value: {other:?}"),
                        };
                        rec.log.lock().unwrap().push(format!(
                            "set_config:{id}:{}:{}",
                            req.config_id.0, value_str
                        ));
                        if rec.hold(req.config_id.0.as_ref()) {
                            hold_open(&cx, r)?;
                            return Ok(());
                        }
                        let mut state = rec.state.lock().unwrap();
                        let model = if req.config_id.0.as_ref() == "model" {
                            state.get_mut(&id).unwrap().0 = value_str.clone();
                            value_str
                        } else {
                            state.get(&id).unwrap().0.clone()
                        };
                        let options: Vec<SessionConfigOption> =
                            serde_json::from_value(options(&model)).unwrap();
                        r.respond(SetSessionConfigOptionResponse::new(options))?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |req: PromptRequest, r: Responder<PromptResponse>, cx: ConnectionTo<Client>| {
                    let rec = prompt.clone();
                    async move {
                        let id = req.session_id.0.to_string();
                        rec.log.lock().unwrap().push(format!("prompt:{id}"));
                        rec.prompt_sessions.lock().unwrap().push(id.clone());
                        let gated = rec.gated.load(std::sync::atomic::Ordering::SeqCst);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            if gated {
                                rec.gate.acquire().await.unwrap().forget();
                            }
                            connection.send_notification(SessionNotification::new(
                                req.session_id,
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new(format!("answer from {id}"))),
                                )),
                            ))?;
                            r.respond(PromptResponse::new(StopReason::EndTurn))?;
                            Ok(())
                        })?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                move |req: CancelNotification, _| {
                    let rec = cancel.clone();
                    async move {
                        rec.log.lock().unwrap().push(format!("cancel:{}", req.session_id.0));
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                move |req: CloseSessionRequest, r: Responder<CloseSessionResponse>, _| {
                    let rec = close.clone();
                    async move {
                        rec.log.lock().unwrap().push(format!("close:{}", req.session_id.0));
                        r.respond(CloseSessionResponse::new())?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(agent)
            .await
            .unwrap();
    });
    let backend = AcpBackend::connect(
        client,
        AcpConfig {
            cwd: std::env::temp_dir(),
            ..config
        },
    )
    .await
    .unwrap();
    (rec, Arc::new(backend))
}

fn fork_fake() -> Fake {
    Fake::new(true)
}

fn key(name: &str) -> SessionId {
    SessionId::parse(name).unwrap()
}

async fn configure(backend: &AcpBackend, session: &SessionId, config: EffectiveConfig) {
    backend
        .configure_session(session, &SessionSpec { config, cwd: None })
        .await
        .unwrap();
}

/// Run one turn to its terminal event and return the text the adapter streamed.
async fn turn(backend: &AcpBackend, session: &SessionId) -> String {
    let mut stream = backend
        .prompt(session, vec![Part { text: "go".into() }])
        .await
        .unwrap();
    let mut text = String::new();
    while let Some(update) = stream.next().await {
        if let bridge_core::ports::Update::Text(chunk) = update.unwrap() {
            text.push_str(&chunk);
        }
    }
    text
}

/// A started source session: configured with the default config and one settled turn.
async fn started_source(backend: &AcpBackend, name: &str) -> SessionId {
    let source = key(name);
    configure(backend, &source, EffectiveConfig::default()).await;
    assert_eq!(turn(backend, &source).await, "answer from mint-0");
    source
}

fn refusal(error: &BridgeError) -> ForkRefusal {
    match error {
        BridgeError::ForkRefused { reason } => *reason,
        other => panic!("expected a fork refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn fork_sends_one_session_fork_with_the_source_session_id_and_prompts_the_returned_session() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(&backend, &target, EffectiveConfig::default()).await;

    backend.fork_support().expect("adapter advertises fork");
    backend.fork_session(&source, &target).await.unwrap();

    assert_eq!(fake.entries("fork"), ["fork:mint-0->fork-0"]);
    let params = fake.fork_params.lock().unwrap().clone();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0]["sessionId"], "mint-0");
    assert!(params[0]["cwd"]
        .as_str()
        .is_some_and(|cwd| cwd.starts_with('/')));
    assert!(
        fake.entries("new").len() == 1,
        "the target is minted by the fork, not by session/new: {:?}",
        fake.log()
    );

    assert_eq!(turn(&backend, &target).await, "answer from fork-0");
    assert_eq!(
        fake.prompt_sessions.lock().unwrap().clone(),
        ["mint-0", "fork-0"]
    );
}

#[tokio::test]
async fn forks_and_their_source_each_prompt_only_their_own_session() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let (a, b) = (key("fork-a"), key("fork-b"));
    for target in [&a, &b] {
        configure(&backend, target, EffectiveConfig::default()).await;
        backend.fork_session(&source, target).await.unwrap();
    }
    assert_eq!(
        fake.entries("fork"),
        ["fork:mint-0->fork-0", "fork:mint-0->fork-1"]
    );

    assert_eq!(turn(&backend, &a).await, "answer from fork-0");
    assert_eq!(turn(&backend, &b).await, "answer from fork-1");
    assert_eq!(turn(&backend, &source).await, "answer from mint-0");
    assert_eq!(turn(&backend, &a).await, "answer from fork-0");
    assert_eq!(
        fake.prompt_sessions.lock().unwrap().clone(),
        ["mint-0", "fork-0", "fork-1", "mint-0", "fork-0"]
    );
}

#[tokio::test]
async fn two_forks_of_one_source_prompt_concurrently() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let (a, b) = (key("fork-a"), key("fork-b"));
    for target in [&a, &b] {
        configure(&backend, target, EffectiveConfig::default()).await;
        backend.fork_session(&source, target).await.unwrap();
    }
    // Hold every reply until both prompts are on the wire: neither fork's turn may wait for the other.
    fake.gate_prompts();
    let (first, second) = (backend.clone(), backend.clone());
    let (a2, b2) = (a.clone(), b.clone());
    let run_a = tokio::spawn(async move { turn(&first, &a2).await });
    let run_b = tokio::spawn(async move { turn(&second, &b2).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while fake.prompt_sessions.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("both forks' prompts reach the adapter before either reply");
    fake.release_prompts(2);
    let mut answers = [run_a.await.unwrap(), run_b.await.unwrap()];
    answers.sort();
    assert_eq!(answers, ["answer from fork-0", "answer from fork-1"]);
}

#[tokio::test]
async fn the_fork_is_offered_mcp_servers_rendered_for_its_cwd_with_the_loopback_marker() {
    use bridge_core::mcp::{McpEnvValueSourceV1, McpServerSpec};
    let spec = McpServerSpec {
        name: "nav".into(),
        command: "/opt/nav".into(),
        args: vec!["--repo".into(), "{cwd}".into()],
        env: vec![
            (
                "ROOT".into(),
                McpEnvValueSourceV1::PublicLiteral("{cwd}/x".into()),
            ),
            // A configured value can never pre-empt or duplicate the reserved marker.
            (
                "A2A_BRIDGE_MCP_CALL_DEPTH".into(),
                McpEnvValueSourceV1::PublicLiteral("0".into()),
            ),
        ],
    };
    let (fake, backend) = connect_with(
        fork_fake(),
        AcpConfig {
            mcp: vec![spec],
            ..AcpConfig::default()
        },
    )
    .await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    backend
        .configure_session(
            &target,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/work/other").unwrap()),
            },
        )
        .await
        .unwrap();
    backend.fork_session(&source, &target).await.unwrap();

    let params = fake.fork_params.lock().unwrap()[0].clone();
    let servers = params["mcpServers"].as_array().expect("mcpServers is sent");
    assert_eq!(servers.len(), 1, "{params}");
    let args: Vec<_> = servers[0]["args"].as_array().unwrap().iter().collect();
    assert_eq!(args, ["--repo", "/work/other"], "{params}");
    let env: Vec<(String, String)> = servers[0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["name"].as_str().unwrap().into(),
                e["value"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        env.contains(&("ROOT".into(), "/work/other/x".into())),
        "{env:?}"
    );
    let markers: Vec<_> = env
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("A2A_BRIDGE_MCP_CALL_DEPTH"))
        .collect();
    assert_eq!(markers.len(), 1, "exactly one depth marker: {env:?}");
    assert_eq!(markers[0].1, "1");
}

#[tokio::test]
async fn forks_created_at_the_same_moment_are_all_created() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let targets: Vec<_> = (0..4).map(|n| key(&format!("fork-{n}"))).collect();
    for target in &targets {
        configure(&backend, target, EffectiveConfig::default()).await;
    }
    // Sibling forks queue behind each other's `session/fork`; none mistakes another for a busy source.
    let results = futures::future::join_all(
        targets
            .iter()
            .map(|target| backend.fork_session(&source, target)),
    )
    .await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(fake.entries("fork").len(), 4);
    let mut forked: Vec<_> = fake.state.lock().unwrap().keys().cloned().collect();
    forked.sort();
    assert_eq!(forked, ["fork-0", "fork-1", "fork-2", "fork-3", "mint-0"]);
}

#[tokio::test]
async fn refusals_send_no_fork_and_no_prompt() {
    // Adapter without the capability.
    let (fake, backend) = connect(Fake::new(false)).await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(&backend, &target, EffectiveConfig::default()).await;
    assert_eq!(backend.fork_support(), Err(ForkRefusal::AdapterUnsupported));
    let error = backend.fork_session(&source, &target).await.unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::AdapterUnsupported);
    assert!(fake.entries("fork").is_empty());
    assert_eq!(
        fake.prompt_sessions.lock().unwrap().len(),
        1,
        "only the source's own turn"
    );

    // Unknown, never-started, target-in-use and busy sources, on a capable adapter.
    let (fake, backend) = connect(fork_fake()).await;
    let target = key("tgt");
    configure(&backend, &target, EffectiveConfig::default()).await;
    let error = backend
        .fork_session(&key("nope"), &target)
        .await
        .unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::SourceNotStarted);

    // A configured session that never took a turn has no agent session to fork.
    let unstarted = key("unstarted");
    configure(&backend, &unstarted, EffectiveConfig::default()).await;
    let error = backend.fork_session(&unstarted, &target).await.unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::SourceNotStarted);

    let source = started_source(&backend, "src").await;
    let in_use = key("in-use");
    configure(&backend, &in_use, EffectiveConfig::default()).await;
    assert_eq!(turn(&backend, &in_use).await, "answer from mint-1");
    let error = backend.fork_session(&source, &in_use).await.unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::TargetInUse);

    fake.gate_prompts();
    let busy = backend.clone();
    let busy_source = source.clone();
    let running = tokio::spawn(async move { turn(&busy, &busy_source).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while fake.prompt_sessions.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the source's turn is in flight");
    let error = backend.fork_session(&source, &target).await.unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::SourceBusy);
    assert!(
        fake.entries("fork").is_empty(),
        "no refusal reached the adapter"
    );
    fake.release_prompts(1);
    running.await.unwrap();
    // The refused source is untouched: it forks once it is idle.
    backend.fork_session(&source, &target).await.unwrap();
    assert_eq!(fake.entries("fork").len(), 1);
}

#[tokio::test]
async fn a_containerized_reader_refuses_to_fork() {
    let reap = ContainerReap::from_legacy("docker", "reader", Arc::new(|_, _| {}));
    let (fake, backend) = connect_with(
        fork_fake(),
        AcpConfig {
            container: Some(reap),
            ..AcpConfig::default()
        },
    )
    .await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(&backend, &target, EffectiveConfig::default()).await;
    let error = backend.fork_session(&source, &target).await.unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::BackendUnsupported);
    assert!(fake.entries("fork").is_empty());
}

#[tokio::test]
async fn per_message_model_and_mode_overrides_apply_to_the_forked_session() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(
        &backend,
        &target,
        EffectiveConfig {
            model: Some("good".into()),
            mode: Some("ask".into()),
            effort: Some(bridge_core::domain::Effort::Low),
        },
    )
    .await;
    backend.fork_session(&source, &target).await.unwrap();

    let log = fake.log();
    let fork_at = log.iter().position(|e| e == "fork:mint-0->fork-0").unwrap();
    assert!(
        log[fork_at + 1..].contains(&"set_mode:fork-0:ask".to_owned())
            && log[fork_at + 1..].contains(&"set_config:fork-0:model:good".to_owned())
            && log[fork_at + 1..].contains(&"set_config:fork-0:effort:low".to_owned()),
        "the overrides follow the fork, on the forked session: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|e| e.contains("mint-0:ask") || e.contains("mint-0:model:good")),
        "the source session keeps its own config: {log:?}"
    );
    assert_eq!(
        fake.state.lock().unwrap()["mint-0"],
        ("model".into(), "code".into())
    );
    assert_eq!(
        fake.state.lock().unwrap()["fork-0"],
        ("good".into(), "ask".into())
    );
}

#[tokio::test]
async fn the_forked_session_is_offered_the_target_cwd() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    backend
        .configure_session(
            &target,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/work/other").unwrap()),
            },
        )
        .await
        .unwrap();
    backend.fork_session(&source, &target).await.unwrap();
    assert_eq!(fake.fork_params.lock().unwrap()[0]["cwd"], "/work/other");
}

#[tokio::test]
async fn cancelling_and_releasing_one_side_leaves_the_other_usable() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(&backend, &target, EffectiveConfig::default()).await;
    backend.fork_session(&source, &target).await.unwrap();

    // Cancelling the fork's turn cancels only the fork's agent session.
    fake.gate_prompts();
    let cancelled = backend.clone();
    let cancelled_target = target.clone();
    let running = tokio::spawn(async move {
        let mut stream = cancelled
            .prompt(&cancelled_target, vec![Part { text: "go".into() }])
            .await
            .unwrap();
        while stream.next().await.is_some() {}
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while fake.prompt_sessions.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    backend.cancel(&target).await.unwrap();
    fake.release_prompts(1);
    let _ = running.await;
    assert_eq!(fake.entries("cancel"), ["cancel:fork-0"]);

    // Releasing the source leaves the fork usable ...
    fake.gated.store(false, std::sync::atomic::Ordering::SeqCst);
    backend.release_session(&source).await;
    assert_eq!(turn(&backend, &target).await, "answer from fork-0");

    // ... and the source's release cancelled only the source's own agent session.
    assert_eq!(fake.entries("cancel"), ["cancel:fork-0", "cancel:mint-0"]);
    backend.release_session(&target).await;
}

#[tokio::test]
async fn releasing_the_fork_leaves_the_source_usable() {
    let (fake, backend) = connect(fork_fake()).await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(&backend, &target, EffectiveConfig::default()).await;
    backend.fork_session(&source, &target).await.unwrap();
    assert_eq!(turn(&backend, &target).await, "answer from fork-0");
    backend.release_session(&target).await;
    assert!(
        !fake.entries("close").contains(&"close:mint-0".to_owned()),
        "releasing the fork never closes the source: {:?}",
        fake.log()
    );
    assert_eq!(turn(&backend, &source).await, "answer from mint-0");
}

#[tokio::test]
async fn describe_options_reports_fork_only_for_an_adapter_that_advertises_it() {
    for (fake, expected) in [(fork_fake(), true), (Fake::new(false), false)] {
        let (_fake, backend) = connect(fake).await;
        let caps = backend
            .describe_options(std::path::Path::new("/tmp"))
            .await
            .unwrap();
        assert_eq!(caps.fork, expected);
        let rendered = bridge_core::catalog::caps_to_json(&caps);
        assert_eq!(rendered.get("fork").is_some(), expected);
    }
}

#[tokio::test]
async fn an_adapter_that_never_answers_session_fork_times_out_and_frees_the_source_and_its_siblings(
) {
    let (fake, backend) = connect_with(
        fork_fake(),
        AcpConfig {
            fork_timeout: Duration::from_millis(200),
            ..AcpConfig::default()
        },
    )
    .await;
    let source = started_source(&backend, "src").await;
    let (hung, sibling) = (key("hung"), key("sibling"));
    for target in [&hung, &sibling] {
        configure(&backend, target, EffectiveConfig::default()).await;
    }
    fake.silent_forks
        .store(1, std::sync::atomic::Ordering::SeqCst);

    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        backend.fork_session(&source, &hung),
    )
    .await
    .expect("the fork is bounded")
    .unwrap_err();
    assert_eq!(refusal(&error), ForkRefusal::Timeout);
    assert!(started.elapsed() < Duration::from_secs(5));

    // The source's turn lock and the sibling queue were both freed.
    assert_eq!(turn(&backend, &source).await, "answer from mint-0");
    tokio::time::timeout(
        Duration::from_secs(10),
        backend.fork_session(&source, &sibling),
    )
    .await
    .expect("a sibling fork is not held by the stalled one")
    .unwrap();
    assert_eq!(turn(&backend, &sibling).await, "answer from fork-0");
    backend.release_session(&hung).await;
}

// Generous enough that a loaded CI host does not trip a healthy step, short enough to keep tests fast.
const SHORT_FORK_TIMEOUT: Duration = Duration::from_millis(500);

/// A configuration that makes a fork's target set the mode, the model and the effort.
fn full_config() -> EffectiveConfig {
    EffectiveConfig {
        model: Some("good".into()),
        mode: Some("ask".into()),
        effort: Some(bridge_core::domain::Effort::Low),
    }
}

async fn connect_closing(config: AcpConfig) -> (Arc<Fake>, Arc<AcpBackend>) {
    let mut fake = fork_fake();
    fake.advertise_close = true;
    connect_with(fake, config).await
}

#[tokio::test]
async fn an_adapter_that_stalls_a_fork_configuration_step_times_out_and_frees_everything() {
    for held in ["mode", "model", "effort"] {
        let (fake, backend) = connect_closing(AcpConfig {
            fork_timeout: SHORT_FORK_TIMEOUT,
            ..AcpConfig::default()
        })
        .await;
        let source = started_source(&backend, "src").await;
        let (hung, sibling) = (key("hung"), key("sibling"));
        for target in [&hung, &sibling] {
            configure(&backend, target, full_config()).await;
        }
        *fake.held_config.lock().unwrap() = Some(held);

        let started = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            backend.fork_session(&source, &hung),
        )
        .await
        .unwrap_or_else(|_| panic!("{held}: the fork is bounded"))
        .unwrap_err();
        assert_eq!(refusal(&error), ForkRefusal::Timeout, "{held}");
        assert!(started.elapsed() < Duration::from_secs(5), "{held}");
        assert_eq!(
            fake.entries("fork:"),
            vec!["fork:mint-0->fork-0".to_owned()],
            "{held}: the adapter did answer session/fork"
        );

        // No prompt reached the abandoned fork, and the source and a sibling still work.
        assert_eq!(
            turn(&backend, &source).await,
            "answer from mint-0",
            "{held}"
        );
        tokio::time::timeout(
            Duration::from_secs(10),
            backend.fork_session(&source, &sibling),
        )
        .await
        .unwrap_or_else(|_| panic!("{held}: a sibling is not held by the stalled fork"))
        .unwrap();
        assert_eq!(
            turn(&backend, &sibling).await,
            "answer from fork-1",
            "{held}"
        );

        // Releasing the target closes the session the adapter returned, and its id is reusable.
        backend.release_session(&hung).await;
        assert!(
            fake.entries("close:").contains(&"close:fork-0".to_owned()),
            "{held}: the returned fork session is closed: {:?}",
            fake.log()
        );
        configure(&backend, &hung, full_config()).await;
        backend.fork_session(&source, &hung).await.unwrap();
        assert_eq!(turn(&backend, &hung).await, "answer from fork-2", "{held}");
        assert_eq!(
            fake.prompt_sessions.lock().unwrap().clone(),
            ["mint-0", "mint-0", "fork-1", "fork-2"],
            "{held}: nothing was prompted on the abandoned fork"
        );
    }
}

#[tokio::test]
async fn a_caller_dropped_while_a_fork_is_configuring_does_not_leave_the_target_stranded() {
    let (fake, backend) = connect_closing(AcpConfig {
        fork_timeout: SHORT_FORK_TIMEOUT,
        ..AcpConfig::default()
    })
    .await;
    let source = started_source(&backend, "src").await;
    let target = key("tgt");
    configure(&backend, &target, full_config()).await;
    *fake.held_config.lock().unwrap() = Some("mode");

    // The client disconnects while the adapter holds the mode change.
    let requesting = tokio::spawn({
        let (backend, source, target) = (backend.clone(), source.clone(), target.clone());
        async move { backend.fork_session(&source, &target).await }
    });
    while !fake
        .log()
        .iter()
        .any(|entry| entry.starts_with("set_mode:"))
    {
        tokio::task::yield_now().await;
    }
    requesting.abort();
    assert!(requesting.await.unwrap_err().is_cancelled());

    // The detached setup ends at the deadline: the same target is forkable again, not held
    // behind it for good.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match backend.fork_session(&source, &target).await {
                Ok(()) => break,
                Err(error) => assert_eq!(refusal(&error), ForkRefusal::Timeout),
            }
        }
    })
    .await
    .expect("the abandoned setup is bounded");
    // Retries made while the abandoned setup still held the target may have forked too: the
    // session that answers is the last one the adapter returned.
    let last = fake.entries("fork:").len() - 1;
    assert!(last >= 1, "the abandoned fork is not the one prompted");
    assert_eq!(
        turn(&backend, &target).await,
        format!("answer from fork-{last}")
    );
    backend.release_session(&target).await;
    assert!(
        fake.entries("close:").contains(&"close:fork-0".to_owned()),
        "the abandoned fork session is closed: {:?}",
        fake.log()
    );
}

#[tokio::test]
async fn siblings_queued_behind_a_stalled_fork_fork_once_it_times_out() {
    let (fake, backend) = connect_with(
        fork_fake(),
        AcpConfig {
            fork_timeout: SHORT_FORK_TIMEOUT,
            ..AcpConfig::default()
        },
    )
    .await;
    let source = started_source(&backend, "src").await;
    let targets: Vec<SessionId> = (0..4).map(|n| key(&format!("t{n}"))).collect();
    for target in &targets {
        configure(&backend, target, EffectiveConfig::default()).await;
    }
    fake.silent_forks
        .store(1, std::sync::atomic::Ordering::SeqCst);

    let started = std::time::Instant::now();
    let first = tokio::spawn({
        let (backend, source, target) = (backend.clone(), source.clone(), targets[0].clone());
        async move { backend.fork_session(&source, &target).await }
    });
    while fake.fork_params.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    let queued = futures::future::join_all(
        targets[1..]
            .iter()
            .map(|target| backend.fork_session(&source, target)),
    )
    .await;
    assert_eq!(
        refusal(&first.await.unwrap().unwrap_err()),
        ForkRefusal::Timeout
    );
    // The stalled fork holds the queue for one deadline; the siblings behind it then fork.
    for result in queued {
        result.unwrap();
    }
    assert!(
        started.elapsed() < SHORT_FORK_TIMEOUT * 3,
        "siblings behind one stalled fork waited more than its deadline: {:?}",
        started.elapsed()
    );
    assert_eq!(fake.fork_params.lock().unwrap().len(), 4);
    assert_eq!(turn(&backend, &source).await, "answer from mint-0");
}

#[tokio::test]
async fn a_burst_of_healthy_forks_longer_than_one_deadline_all_fork() {
    let (fake, backend) = connect_with(
        fork_fake(),
        AcpConfig {
            fork_timeout: SHORT_FORK_TIMEOUT,
            ..AcpConfig::default()
        },
    )
    .await;
    let source = started_source(&backend, "src").await;
    let targets: Vec<SessionId> = (0..8).map(|n| key(&format!("b{n}"))).collect();
    for target in &targets {
        configure(&backend, target, EffectiveConfig::default()).await;
    }
    // Each answer takes well under one deadline, but the eight queued forks take more than two.
    fake.fork_delay_ms
        .store(150, std::sync::atomic::Ordering::SeqCst);

    let started = std::time::Instant::now();
    let results = futures::future::join_all(
        targets
            .iter()
            .map(|target| backend.fork_session(&source, target)),
    )
    .await;
    for result in results {
        result.unwrap();
    }
    assert!(
        started.elapsed() > SHORT_FORK_TIMEOUT * 2,
        "the burst finished within two deadlines, so it does not exercise queueing: {:?}",
        started.elapsed()
    );
    assert_eq!(fake.fork_params.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn issue275_fresh_configuration_timeout_releases_unpublished_session() {
    for held in ["mode", "model", "effort"] {
        let (fake, backend) = connect_closing(AcpConfig {
            fork_timeout: SHORT_FORK_TIMEOUT,
            ..AcpConfig::default()
        })
        .await;
        let session = key("fresh");
        configure(&backend, &session, full_config()).await;
        *fake.held_config.lock().unwrap() = Some(held);
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            backend.prompt(&session, vec![Part { text: "go".into() }]),
        )
        .await
        .expect("bounded configuration");
        let Err(error) = result else {
            panic!("stalled {held} allowed prompt")
        };
        assert!(
            format!("{error:?}").contains("acp.config.timeout"),
            "{error:?}"
        );
        assert!(fake.prompt_sessions.lock().unwrap().is_empty());
        backend.release_session(&session).await;
        assert!(fake.entries("close:").contains(&"close:mint-0".to_owned()));
        configure(&backend, &session, full_config()).await;
        assert_eq!(turn(&backend, &session).await, "answer from mint-1");
    }
}

#[tokio::test]
async fn fork_clamps_unanswered_session_set_title_inside_fork_deadline() {
    let mut fake = Fake::new(true);
    fake.advertise_title = true;
    let (fake, backend) = connect_with(
        fake,
        AcpConfig {
            fork_timeout: Duration::from_millis(350),
            rename_new_sessions: true,
            rename_timeout: Duration::from_secs(5),
            ..AcpConfig::default()
        },
    )
    .await;

    let source = key("source-title-clamp");
    configure(&backend, &source, full_config()).await;
    assert_eq!(turn(&backend, &source).await, "answer from mint-0");

    // Required fork setup takes 200ms of the 350ms fork deadline, leaving ~150ms.
    // An unanswered session/set_title (with 5s rename_timeout) must be clamped
    // inside the remaining fork deadline so the fork publishes and serves its
    // first turn instead of failing with fork_timeout.
    fake.fork_delay_ms
        .store(200, std::sync::atomic::Ordering::SeqCst);
    fake.hang_title
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let target = key("fork-title-clamp");
    configure(&backend, &target, full_config()).await;
    backend
        .fork_session(&source, &target)
        .await
        .expect("unanswered best-effort session/set_title must not abort a ready fork");

    assert_eq!(
        fake.entries("set_title:fork-0").len(),
        1,
        "one native session/set_title attempt must have been sent for the fork"
    );
    assert_eq!(
        turn(&backend, &target).await,
        "answer from fork-0",
        "forked target must serve its first prompt without fallback to /rename"
    );
}

#[tokio::test]
async fn fork_skips_legacy_slash_rename_when_full_bound_does_not_fit() {
    // Adapter does NOT advertise `sessionCapabilities.title`, so naming would
    // use the legacy `/rename` prompt. With fork_timeout=350ms, fork_delay=200ms,
    // and rename_timeout=5s, the full rename bound cannot fit inside the fork
    // deadline, so `/rename` must be skipped (zero `/rename` prompts sent).
    let fake = Fake::new(true);
    let (fake, backend) = connect_with(
        fake,
        AcpConfig {
            fork_timeout: Duration::from_millis(350),
            rename_new_sessions: true,
            rename_timeout: Duration::from_secs(5),
            ..AcpConfig::default()
        },
    )
    .await;

    let source = key("source-legacy-skip");
    configure(&backend, &source, full_config()).await;
    assert_eq!(turn(&backend, &source).await, "answer from mint-0");

    fake.fork_delay_ms
        .store(200, std::sync::atomic::Ordering::SeqCst);
    let target = key("fork-legacy-skip");
    configure(&backend, &target, full_config()).await;
    backend
        .fork_session(&source, &target)
        .await
        .expect("fork must succeed by skipping legacy /rename when full bound does not fit");

    assert!(
        fake.entries("prompt:fork-0").is_empty(),
        "legacy /rename prompt must not be sent when its full bound does not fit in fork_deadline"
    );
    assert_eq!(turn(&backend, &target).await, "answer from fork-0");
}
