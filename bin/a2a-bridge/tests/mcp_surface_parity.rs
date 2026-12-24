mod common;

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use bridge_core::{
    accounting::{AccountingV1, BillingIdentityProviderV1, BillingIdentityV1, UsageAttemptV1},
    domain::*,
    error::BridgeError,
    governance::*,
    ids::*,
    orch::{ReconcileOutcome, TerminalUsage, UsageSnapshot},
    ports::*,
    routing::*,
    session_cwd::SessionCwd,
};
use bridge_registry::registry::{Registry, SpawnFn};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

struct ParityBackend {
    can_fork: bool,
    fail_prompt: std::sync::atomic::AtomicBool,
    hold_prompt: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
    prompts: AtomicUsize,
    releases: AtomicUsize,
    forks: Mutex<Vec<(SessionId, SessionId)>>,
    configured: Mutex<Vec<(SessionId, EffectiveConfig)>>,
    reconciled: Mutex<Vec<(SessionId, EffectiveConfig)>>,
    inputs: Mutex<Vec<(SessionId, Vec<Part>)>>,
}

impl ParityBackend {
    fn new(can_fork: bool) -> Arc<Self> {
        Arc::new(Self {
            can_fork,
            fail_prompt: std::sync::atomic::AtomicBool::new(false),
            hold_prompt: None,
            prompts: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            forks: Mutex::new(Vec::new()),
            configured: Mutex::new(Vec::new()),
            reconciled: Mutex::new(Vec::new()),
            inputs: Mutex::new(Vec::new()),
        })
    }

    fn with_hold(
        can_fork: bool,
        hold: Arc<(tokio::sync::Notify, tokio::sync::Notify)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            can_fork,
            fail_prompt: std::sync::atomic::AtomicBool::new(false),
            hold_prompt: Some(hold),
            prompts: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            forks: Mutex::new(Vec::new()),
            configured: Mutex::new(Vec::new()),
            reconciled: Mutex::new(Vec::new()),
            inputs: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl AgentBackend for ParityBackend {
    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        Ok(BackendResourceFlightV1::LegacyV2)
    }

    fn fork_support(&self) -> Result<(), bridge_core::error::ForkRefusal> {
        if self.can_fork {
            Ok(())
        } else {
            Err(bridge_core::error::ForkRefusal::AdapterUnsupported)
        }
    }

    async fn configure_session(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        self.configured
            .lock()
            .unwrap()
            .push((session.clone(), spec.config.clone()));
        Ok(())
    }

    async fn reconcile_config(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<ReconcileOutcome, BridgeError> {
        self.reconciled
            .lock()
            .unwrap()
            .push((session.clone(), spec.config.clone()));
        Ok(ReconcileOutcome::Applied)
    }

    async fn fork_session(
        &self,
        source: &SessionId,
        target: &SessionId,
    ) -> Result<(), BridgeError> {
        if !self.can_fork {
            return Err(BridgeError::ForkRefused {
                reason: bridge_core::error::ForkRefusal::AdapterUnsupported,
            });
        }
        if !self
            .inputs
            .lock()
            .unwrap()
            .iter()
            .any(|(session, _)| session == source)
        {
            return Err(BridgeError::ForkRefused {
                reason: bridge_core::error::ForkRefusal::SourceNotStarted,
            });
        }
        self.forks
            .lock()
            .unwrap()
            .push((source.clone(), target.clone()));
        Ok(())
    }

    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        self.inputs.lock().unwrap().push((session.clone(), parts));
        if let Some(hold) = &self.hold_prompt {
            if self.prompts.load(Ordering::SeqCst) == 2 {
                hold.0.notify_one();
                hold.1.notified().await;
            }
        }
        if self.fail_prompt.load(Ordering::SeqCst) {
            return Err(BridgeError::AgentFailure {
                diagnostic: Box::new(
                    serde_json::from_value(json!({
                        "schema_version": 1,
                        "failed_phase": "prompt_start",
                        "class": "quota_exhausted",
                        "disposition": "fatal",
                        "code": "fixture.quota",
                        "summary": "quota exhausted",
                        "causes": [],
                        "stderr_observed": false,
                        "stderr_line_count": 0,
                        "prompt_may_have_been_accepted": false
                    }))
                    .unwrap(),
                ),
            });
        }
        Ok(Box::pin(futures::stream::iter([
            Ok(Update::Usage(UsageSnapshot {
                terminal: Some(TerminalUsage {
                    total_tokens: 12,
                    input_tokens: Some(8),
                    output_tokens: Some(4),
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                }),
                ..Default::default()
            })),
            Ok(Update::Text("answer".into())),
            Ok(Update::done("end_turn")),
        ])))
    }

    async fn release_session_checked(
        &self,
        _session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(BackendCleanupDispositionV1::Complete)
    }

    async fn forget_session(&self, _session: &SessionId) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }

    async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct Billing;
impl BillingIdentityProviderV1 for Billing {
    fn identity(&self, agent: &str, model: Option<&str>) -> Option<BillingIdentityV1> {
        Some(BillingIdentityV1 {
            account_group: format!("{agent}:{}", model.unwrap_or("default")),
            billing_mode: "metered".into(),
        })
    }
}

struct ParityFixture {
    dir: tempfile::TempDir,
    scope: std::path::PathBuf,
    registry: Arc<dyn AgentRegistry>,
    coord: Arc<bridge_coordinator::Coordinator>,
    source: Arc<ParityBackend>,
    target: Arc<ParityBackend>,
    alt: Arc<ParityBackend>,
    nofork: Arc<ParityBackend>,
    last: Arc<ParityBackend>,
    other: Arc<ParityBackend>,
}

impl ParityFixture {
    fn new(budget_rules: Option<Vec<BudgetRuleV1>>) -> Self {
        Self::build(budget_rules, None, false)
    }

    fn build(
        budget_rules: Option<Vec<BudgetRuleV1>>,
        hold_alt: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
        with_fallback: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("scope");
        std::fs::create_dir(&scope).unwrap();
        let store = Arc::new(if budget_rules.is_some() {
            bridge_store::sqlite::SqliteStore::open_in_memory_with_clock(Arc::new(|| 86_400_000))
                .unwrap()
        } else {
            bridge_store::sqlite::SqliteStore::open_shared_history(&dir.path().join("tasks.sqlite"))
                .unwrap()
        });
        let source = ParityBackend::new(true);
        let target = ParityBackend::new(true);
        let alt = match hold_alt {
            Some(hold) => ParityBackend::with_hold(true, hold),
            None => ParityBackend::new(true),
        };
        let nofork = ParityBackend::new(false);
        let last = ParityBackend::new(true);
        let other = ParityBackend::new(true);

        let base = (*common::single_agent_registry("source", source.clone())
            .entry_snapshot(&AgentId::parse("source").unwrap())
            .unwrap())
        .clone();

        let make_entry = |name: &str, model: &str, mode: Option<&str>, extra_arg: Option<&str>| {
            let mut e = base.clone();
            e.id = AgentId::parse(name).unwrap();
            e.model = Some(model.into());
            e.effort = Some(Effort::Medium);
            e.mode = mode.map(str::to_owned);
            e.cwd = Some(scope.display().to_string());
            if let Some(arg) = extra_arg {
                e.args.push(arg.into());
            }
            e
        };

        let entries = vec![
            make_entry("source", "provider-source/m1", Some("read-only"), None),
            make_entry("target", "provider-target/m1", Some("read-only"), None),
            make_entry("alt", "provider-alt/m1", Some("read-only"), None),
            make_entry("nofork", "provider-nofork/m1", Some("read-only"), None),
            make_entry("last", "provider-last/m1", Some("full-access"), None),
            make_entry(
                "other",
                "provider-other/m1",
                Some("read-only"),
                Some("--extra-tool"),
            ),
        ];
        let snap = RegistrySnapshot {
            billing_identities: vec![],
            default: AgentId::parse("source").unwrap(),
            entries: entries.clone(),
            allowed_cmds: vec!["test-cmd".into()],
        };
        let backends = HashMap::from([
            ("source", source.clone() as Arc<dyn AgentBackend>),
            ("target", target.clone() as Arc<dyn AgentBackend>),
            ("alt", alt.clone() as Arc<dyn AgentBackend>),
            ("nofork", nofork.clone() as Arc<dyn AgentBackend>),
            ("last", last.clone() as Arc<dyn AgentBackend>),
            ("other", other.clone() as Arc<dyn AgentBackend>),
        ]);
        let spawn: SpawnFn = Arc::new(move |entry| {
            let b = backends.get(entry.id.as_str()).unwrap().clone();
            Box::pin(async move { Ok(b) })
        });
        let registry: Arc<dyn AgentRegistry> = Arc::new(Registry::new(snap, spawn).unwrap());
        let sm = Arc::new(bridge_coordinator::session_manager::SessionManager::new(
            registry.clone(),
            Duration::from_secs(600),
        ));
        let mut accounting = AccountingV1 {
            billing: Some(Arc::new(Billing)),
            ..AccountingV1::new(store.clone())
        };
        if let Some(rules) = budget_rules {
            accounting.clock = Arc::new(|| 86_400_000);
            accounting.budget_policy = Some(Arc::new(BudgetPolicyV1::new(rules, vec![]).unwrap()));
        }
        let allowed_root = SessionCwd::parse(&scope.display().to_string()).unwrap();
        let mcp_fallback = if with_fallback {
            let candidate = |entry: &AgentEntry| FallbackCandidateV1 {
                agent: entry.id.clone(),
                model: entry.model.clone().unwrap(),
                posture: CandidatePostureV1 {
                    kind: "acp".into(),
                    cmd: entry.cmd.clone(),
                    cwd: entry.cwd.clone().unwrap(),
                    session_cwd: entry.cwd.clone().unwrap(),
                    mode: entry.mode.clone(),
                    mcp_delivery: "acp".into(),
                    ..Default::default()
                },
            };
            vec![
                FrozenFallbackChainV1 {
                    id: "alt-fallback".into(),
                    source: candidate(&entries[2]),
                    causes: [FallbackCauseV1::QuotaExhausted].into(),
                    steps: vec![candidate(&entries[0])],
                },
                FrozenFallbackChainV1 {
                    id: "target-fallback".into(),
                    source: candidate(&entries[1]),
                    causes: [FallbackCauseV1::QuotaExhausted].into(),
                    steps: vec![candidate(&entries[2])],
                },
            ]
        } else {
            Vec::new()
        };
        let coord = Arc::new(
            bridge_coordinator::Coordinator::new(
                sm,
                None,
                Arc::new(HashMap::new()),
                store.clone(),
                store.clone(),
                Arc::new(bridge_policy::permission::AutoPolicy),
                registry.clone(),
                Arc::new(bridge_coordinator::clock::SystemClock),
                Some(allowed_root),
                None,
                Arc::new(bridge_observ::NoopObserver),
                3,
            )
            .with_workflow_history(Ok(store.clone()))
            .with_accounting(accounting)
            .with_mcp_fallback(mcp_fallback),
        );
        Self {
            dir,
            scope,
            registry,
            coord,
            source,
            target,
            alt,
            nofork,
            last,
            other,
        }
    }

    async fn run_mcp(&self, calls: Vec<(&str, Value)>) -> Vec<Value> {
        let (client, server) = tokio::io::duplex(256 * 1024);
        let (sr, sw) = tokio::io::split(server);
        let coord = self.coord.clone();
        let serve = tokio::spawn(async move {
            bridge_mcp::serve(sr, sw, coord).await.unwrap();
        });
        let (cr, mut cw) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(cr).lines();
        cw.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n\
              {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        )
        .await
        .unwrap();
        let _init = lines.next_line().await.unwrap().unwrap();
        let mut replies = Vec::with_capacity(calls.len());
        for (idx, (name, mut args)) in calls.into_iter().enumerate() {
            if matches!(name, "run" | "continue" | "run_workflow") {
                let id = AttemptIdentity::initial().unwrap();
                let obj = args.as_object_mut().unwrap();
                obj.entry("execution_id")
                    .or_insert_with(|| json!(id.execution_id.as_str()));
                obj.entry("attempt_id")
                    .or_insert_with(|| json!(id.attempt_id.as_str()));
            }
            let frame = json!({
                "jsonrpc": "2.0",
                "id": idx + 2,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            });
            cw.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            replies.push(serde_json::from_str(&line).unwrap());
        }
        // Abort server rather than sending EOF so tests can inspect retained sessions
        // between separate MCP helper invocations if desired.
        serve.abort();
        let _ = serve.await;
        replies
    }

    fn usage_rows(&self) -> Vec<UsageAttemptV1> {
        let conn = rusqlite::Connection::open(self.dir.path().join("tasks.sqlite.usage-v1.sqlite"))
            .unwrap();
        let mut stmt = conn
            .prepare("SELECT record_json FROM usage_attempts_v1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
            .collect()
    }

    fn attempt_summary_count(&self) -> usize {
        let conn = rusqlite::Connection::open(self.dir.path().join("tasks.sqlite")).unwrap();
        conn.query_row("SELECT count(*) FROM workflow_attempt_summaries", [], |r| {
            r.get::<_, i64>(0).map(|v| usize::try_from(v).unwrap())
        })
        .unwrap()
    }
}

fn ok_json(reply: &Value) -> Value {
    assert_ne!(
        reply["result"]["isError"], true,
        "unexpected error: {reply}"
    );
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn err_text(reply: &Value) -> &str {
    assert_eq!(reply["result"]["isError"], true, "expected error: {reply}");
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

#[tokio::test]
async fn mcp_fork_inherits_agent_mints_context_applies_overrides_and_refuses_cleanly() {
    let f = ParityFixture::new(None);
    let cwd = f.scope.display().to_string();

    let replies = f
        .run_mcp(vec![
            // Seed a warm session on non-default agent `alt`.
            (
                "run",
                json!({ "input": "seed context", "context": "src-ctx", "agent": "alt", "cwd": cwd }),
            ),
            // Fork with omitted `context` (auto-minted), omitted `agent` (must inherit `alt`),
            // and model/effort overrides layered on top.
            (
                "run",
                json!({
                    "input": "branch question",
                    "fork_from": "src-ctx",
                    "model": "provider-alt/m2",
                    "effort": "high"
                }),
            ),
            // Refusals (must not hit provider):
            (
                "run",
                json!({ "input": "missing", "fork_from": "no-such-ctx" }),
            ),
            (
                "run",
                json!({ "input": "reuse", "fork_from": "src-ctx", "context": "src-ctx" }),
            ),
            (
                "run",
                json!({ "input": "wrong agent", "fork_from": "src-ctx", "agent": "source" }),
            ),
            (
                "run",
                json!({ "input": "escape", "fork_from": "src-ctx", "cwd": "/etc" }),
            ),
            (
                "run",
                json!({
                    "input": "both",
                    "fork_from": "src-ctx",
                    "handoff_from": "src-ctx",
                    "context": "both-ctx",
                    "agent": "target"
                }),
            ),
            // Clear source, then fork again -> must report fork_source_not_started.
            ("clear", json!({ "context": "src-ctx" })),
            (
                "run",
                json!({ "input": "after clear", "fork_from": "src-ctx" }),
            ),
        ])
        .await;

    let seed = ok_json(&replies[0]);
    assert_eq!(seed["context"], "src-ctx");

    let forked = ok_json(&replies[1]);
    let forked_ctx = forked["context"].as_str().unwrap().to_owned();
    assert_ne!(forked_ctx, "src-ctx");
    assert_eq!(forked["text"], "answer");

    // Verify fork ran on `alt` (inherited, not default `source`) with overridden config.
    assert_eq!(f.source.prompts.load(Ordering::SeqCst), 0);
    assert_eq!(f.alt.prompts.load(Ordering::SeqCst), 2);
    assert_eq!(f.alt.forks.lock().unwrap().len(), 1);
    let configured = f.alt.configured.lock().unwrap().clone();
    // 4 configure_session calls: initial seed (g0), fork target (g0), `clear` reset (g1), and
    // target pre-configure before `fork_session` refuses `SourceNotStarted`.
    assert_eq!(configured.len(), 4);
    assert_eq!(configured[1].1.model.as_deref(), Some("provider-alt/m2"));
    assert_eq!(configured[1].1.effort, Some(Effort::High));
    assert_eq!(configured[1].1.mode.as_deref(), Some("read-only"));

    // Verify refusal codes.
    assert!(
        err_text(&replies[2]).contains("fork_source_not_found"),
        "{}",
        replies[2]
    );
    assert!(
        err_text(&replies[3]).contains("fork_target_in_use"),
        "{}",
        replies[3]
    );
    assert!(
        err_text(&replies[4]).contains("fork_agent_mismatch"),
        "{}",
        replies[4]
    );
    assert!(
        err_text(&replies[5]).contains("fork_cwd_outside_root"),
        "{}",
        replies[5]
    );
    assert!(
        err_text(&replies[6]).contains("handoff_from"),
        "{}",
        replies[6]
    );
    assert_eq!(ok_json(&replies[7])["generation"], 1);
    // After `clear`, the source generation is reset and unstarted -> `fork_source_not_started`.
    assert!(
        err_text(&replies[8]).contains("fork_source_not_started"),
        "{}",
        replies[8]
    );

    // Forked context remains independently usable via `continue` with live model switch.
    let cont_replies = f
        .run_mcp(vec![(
            "continue",
            json!({
                "input": "follow up on fork",
                "context": forked_ctx,
                "model": "provider-alt/m3",
                "effort": "xhigh"
            }),
        )])
        .await;
    assert_eq!(ok_json(&cont_replies[0])["context"], forked_ctx);
    assert_eq!(f.alt.reconciled.lock().unwrap().len(), 1);
    assert_eq!(
        f.alt.reconciled.lock().unwrap()[0].1.model.as_deref(),
        Some("provider-alt/m3")
    );

    // Accounting recorded the forked turn under inherited agent `alt` with overridden model/effort.
    let rows = f.usage_rows();
    assert!(rows.iter().any(|r| {
        r.attribution.agent == "alt"
            && r.attribution.effective_model.as_deref() == Some("provider-alt/m2")
            && r.attribution.effective_effort.as_deref() == Some("high")
            && r.dispatched
            && r.finalized
    }));
}

#[tokio::test]
async fn mcp_fork_works_under_budget_policy_and_refuses_without_provider_calls_when_exhausted() {
    let f = ParityFixture::new(Some(vec![BudgetRuleV1 {
        id: "day-alt".into(),
        selector: BudgetSelectorV1::UtcDayAgent(AgentId::parse("alt").unwrap()),
        limits: BudgetLimitsV1 {
            turns: Some(2),
            terminal_tokens: None,
        },
    }]));
    let cwd = f.scope.display().to_string();

    let replies = f
        .run_mcp(vec![
            (
                "run",
                json!({ "input": "seed", "context": "gov-src", "agent": "alt", "cwd": cwd }),
            ),
            (
                "run",
                json!({
                    "input": "governed fork",
                    "fork_from": "gov-src",
                    "context": "gov-fork",
                    "model": "provider-alt/m2"
                }),
            ),
            // Third turn on `alt` exceeds daily cap (2): fork must refuse BEFORE session/fork or prompt
            // and must not strand `gov-fork-denied` in the session table.
            (
                "run",
                json!({
                    "input": "governed fork over budget",
                    "fork_from": "gov-src",
                    "context": "gov-fork-denied"
                }),
            ),
            // Handoff must be refused under budget policy.
            (
                "run",
                json!({
                    "input": "governed handoff",
                    "handoff_from": "gov-src",
                    "context": "gov-handoff",
                    "agent": "target"
                }),
            ),
        ])
        .await;

    assert_eq!(ok_json(&replies[0])["context"], "gov-src");
    assert_eq!(ok_json(&replies[1])["context"], "gov-fork");
    assert_eq!(f.alt.forks.lock().unwrap().len(), 1);
    assert_eq!(f.alt.prompts.load(Ordering::SeqCst), 2);
    assert_eq!(replies[2]["result"]["isError"], true, "{}", replies[2]);
    assert!(
        f.coord
            .session_manager
            .status(&ContextId::parse("gov-fork-denied").unwrap())
            .await
            .is_none(),
        "rolled-back governed fork must not leak target context"
    );
    assert!(err_text(&replies[3]).contains("handoff_from"));
    assert_eq!(f.target.prompts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mcp_handoff_preview_and_transfer_preserve_verbatim_seed_source_and_caller_isolation() {
    let f = ParityFixture::new(None);
    let cwd = f.scope.display().to_string();

    let replies = f
        .run_mcp(vec![
            (
                "run",
                json!({ "input": "original mcp goal", "context": "old", "agent": "source", "cwd": cwd }),
            ),
            ("handoff_preview", json!({ "context": "old" })),
            (
                "run",
                json!({
                    "input": "next mcp step",
                    "handoff_from": "old",
                    "context": "new",
                    "agent": "target"
                }),
            ),
            // Refusals must never prompt target/last/other:
            (
                "run",
                json!({
                    "input": "duplicate target",
                    "handoff_from": "old",
                    "context": "new",
                    "agent": "target"
                }),
            ),
            (
                "run",
                json!({
                    "input": "same agent",
                    "handoff_from": "old",
                    "context": "same-agent",
                    "agent": "source"
                }),
            ),
            (
                "run",
                json!({
                    "input": "different mode",
                    "handoff_from": "old",
                    "context": "diff-mode",
                    "agent": "last"
                }),
            ),
            (
                "run",
                json!({
                    "input": "different args",
                    "handoff_from": "old",
                    "context": "diff-args",
                    "agent": "other"
                }),
            ),
            (
                "run",
                json!({
                    "input": "missing target context",
                    "handoff_from": "old",
                    "agent": "target"
                }),
            ),
            (
                "run",
                json!({
                    "input": "missing target agent",
                    "handoff_from": "old",
                    "context": "no-agent"
                }),
            ),
            // Source remains warm and usable.
            (
                "continue",
                json!({ "input": "still alive on source", "context": "old" }),
            ),
            // Target also recorded its own transcript so chained preview works.
            ("handoff_preview", json!({ "context": "new" })),
        ])
        .await;

    assert_eq!(ok_json(&replies[0])["context"], "old");
    let preview_seed = ok_json(&replies[1])["seed"].as_str().unwrap().to_owned();
    assert!(preview_seed.contains("Cross-provider handoff"));
    assert!(preview_seed.contains("original mcp goal"));
    assert!(preview_seed.contains("answer"));

    assert_eq!(ok_json(&replies[2])["context"], "new");
    let target_inputs = f.target.inputs.lock().unwrap().clone();
    assert_eq!(target_inputs.len(), 1);
    // Handoff seed must be verbatim at parts[0] — never double-wrapped in compaction preamble!
    assert_eq!(target_inputs[0].1[0].text, preview_seed);
    assert!(!target_inputs[0].1[0]
        .text
        .starts_with("[Summary of earlier context in this session]"));
    assert_eq!(target_inputs[0].1.last().unwrap().text, "next mcp step");

    for denied in &replies[3..=8] {
        assert_eq!(denied["result"]["isError"], true, "{denied}");
    }
    assert_eq!(f.target.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(f.last.prompts.load(Ordering::SeqCst), 0);
    assert_eq!(f.other.prompts.load(Ordering::SeqCst), 0);

    // Source continued cleanly on the original session.
    assert_eq!(ok_json(&replies[9])["context"], "old");
    assert_eq!(f.source.prompts.load(Ordering::SeqCst), 2);

    // Target recorded its own transcript under the MCP caller identity.
    let chained_preview = ok_json(&replies[10])["seed"].as_str().unwrap().to_owned();
    assert!(
        chained_preview.contains("next mcp step"),
        "{chained_preview}"
    );

    // Caller isolation: an A2A caller ("anon") cannot preview an MCP-owned transcript.
    let a2a_caller = CallerId::parse("anon").unwrap();
    let old_ctx = ContextId::parse("old").unwrap();
    assert!(f
        .coord
        .session_manager
        .handoff_preview(&old_ctx, &a2a_caller)
        .await
        .is_err());

    // Accounting recorded independent dispatched+finalized usage rows for source and target.
    let rows = f.usage_rows();
    assert!(rows
        .iter()
        .any(|r| r.attribution.agent == "target" && r.dispatched && r.finalized));
}

#[tokio::test]
async fn mcp_malformed_fork_handoff_and_continue_args_never_admit_or_prompt() {
    let f = ParityFixture::new(None);
    let cwd = f.scope.display().to_string();

    // Seed one live warm context so malformed `continue` or `fork_from` would otherwise dispatch.
    let seed = f
        .run_mcp(vec![(
            "run",
            json!({ "input": "seed", "context": "live-ctx", "agent": "alt", "cwd": cwd }),
        )])
        .await;
    assert_eq!(ok_json(&seed[0])["context"], "live-ctx");
    assert_eq!(f.attempt_summary_count(), 1);
    assert_eq!(f.usage_rows().len(), 1);

    let malformed = f
        .run_mcp(vec![
            ("run", json!({ "input": "bad", "fork_from": null })),
            ("run", json!({ "input": "bad", "handoff_from": null })),
            (
                "run",
                json!({ "input": "bad", "fork_from": "live-ctx", "agent": 123 }),
            ),
            (
                "run",
                json!({ "input": "bad", "fork_from": "live-ctx", "cwd": 42 }),
            ),
            (
                "continue",
                json!({ "input": "bad", "context": "live-ctx", "model": 123 }),
            ),
            (
                "continue",
                json!({ "input": "bad", "context": "live-ctx", "effort": true }),
            ),
        ])
        .await;

    for reply in &malformed {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
    assert_eq!(
        f.attempt_summary_count(),
        1,
        "malformed arguments must refuse before attempt admission"
    );
    assert_eq!(f.usage_rows().len(), 1);
    assert_eq!(f.source.prompts.load(Ordering::SeqCst), 0);
    assert_eq!(f.alt.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(f.alt.forks.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn mcp_fork_adapter_unsupported_source_expired_and_no_fallback_replay() {
    let f = ParityFixture::build(None, None, true);
    let cwd = f.scope.display().to_string();

    // 1. Adapter without fork support -> fork_adapter_unsupported.
    let nofork_replies = f
        .run_mcp(vec![
            (
                "run",
                json!({ "input": "seed", "context": "nf-src", "agent": "nofork", "cwd": cwd }),
            ),
            ("run", json!({ "input": "try fork", "fork_from": "nf-src" })),
        ])
        .await;
    assert_eq!(ok_json(&nofork_replies[0])["context"], "nf-src");
    assert!(
        err_text(&nofork_replies[1]).contains("fork_adapter_unsupported"),
        "{}",
        nofork_replies[1]
    );
    assert_eq!(f.nofork.prompts.load(Ordering::SeqCst), 1);

    // 2. Configured mcp_fallback must NOT replay on fork_from or handoff_from prompt failures.
    let seeded = f
        .run_mcp(vec![
            (
                "run",
                json!({ "input": "seed alt", "context": "fb-alt", "agent": "alt", "cwd": cwd }),
            ),
            (
                "run",
                json!({ "input": "seed src", "context": "fb-src", "agent": "source", "cwd": cwd }),
            ),
        ])
        .await;
    assert_eq!(ok_json(&seeded[0])["context"], "fb-alt");
    assert_eq!(ok_json(&seeded[1])["context"], "fb-src");

    f.alt.fail_prompt.store(true, Ordering::SeqCst);
    f.target.fail_prompt.store(true, Ordering::SeqCst);
    let failed = f
        .run_mcp(vec![
            (
                "run",
                json!({ "input": "fork fails", "fork_from": "fb-alt", "context": "fb-alt-fork" }),
            ),
            (
                "run",
                json!({
                    "input": "handoff fails",
                    "handoff_from": "fb-src",
                    "context": "fb-target",
                    "agent": "target"
                }),
            ),
        ])
        .await;
    assert_eq!(failed[0]["result"]["isError"], true, "{}", failed[0]);
    assert_eq!(failed[1]["result"]["isError"], true, "{}", failed[1]);
    // Neither fallback chain fired: `source` still has only its 1 seed prompt, `alt` has 1 seed + 1 failed fork.
    assert_eq!(f.source.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(f.alt.prompts.load(Ordering::SeqCst), 2);
    assert_eq!(f.target.prompts.load(Ordering::SeqCst), 1);

    // Positive control: under the exact same failing `alt` and fallback policy, an ordinary cold
    // `run` DOES fall back from `alt` -> `source`, proving the fork/handoff non-replay above is active.
    let cold_fallback = f
        .run_mcp(vec![(
            "run",
            json!({ "input": "cold fallback control", "agent": "alt", "cwd": cwd }),
        )])
        .await;
    assert_eq!(ok_json(&cold_fallback[0])["text"], "answer");
    assert_eq!(
        f.source.prompts.load(Ordering::SeqCst),
        2,
        "ordinary cold run must activate the alt -> source fallback chain"
    );

    // 3. Reload retiring `alt`'s lease -> fork_source_expired.
    f.alt.fail_prompt.store(false, Ordering::SeqCst);
    let mut updated_alt = (*f
        .registry
        .entry_snapshot(&AgentId::parse("alt").unwrap())
        .unwrap())
    .clone();
    updated_alt.args.push("--reloaded".into());
    let mut entries = Vec::new();
    for id in f.registry.list() {
        if id.as_str() == "alt" {
            entries.push(updated_alt.clone());
        } else {
            entries.push((*f.registry.entry_snapshot(&id).unwrap()).clone());
        }
    }
    f.registry
        .apply(RegistrySnapshot {
            billing_identities: vec![],
            default: AgentId::parse("source").unwrap(),
            entries,
            allowed_cmds: vec!["test-cmd".into()],
        })
        .await
        .unwrap();
    let expired = f
        .run_mcp(vec![(
            "run",
            json!({ "input": "after reload", "fork_from": "fb-alt" }),
        )])
        .await;
    assert!(
        err_text(&expired[0]).contains("fork_source_expired"),
        "{}",
        expired[0]
    );
}

#[tokio::test]
async fn mcp_pipe_disconnect_during_fork_runs_shutdown_and_releases_sessions() {
    let hold = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let f = ParityFixture::build(None, Some(hold.clone()), false);
    let cwd = f.scope.display().to_string();

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server);
    let coord = f.coord.clone();
    let serve = tokio::spawn(async move { bridge_mcp::serve(sr, sw, coord).await });

    let (cr, mut cw) = tokio::io::split(client);
    let mut lines = tokio::io::BufReader::new(cr).lines();
    cw.write_all(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n\
          {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
    )
    .await
    .unwrap();
    let _init = lines.next_line().await.unwrap().unwrap();

    let id1 = AttemptIdentity::initial().unwrap();
    let seed_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "run",
            "arguments": {
                "input": "seed",
                "context": "disc-src",
                "agent": "alt",
                "cwd": cwd,
                "execution_id": id1.execution_id.as_str(),
                "attempt_id": id1.attempt_id.as_str()
            }
        }
    });
    cw.write_all(format!("{seed_req}\n").as_bytes())
        .await
        .unwrap();
    let seed_reply: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ok_json(&seed_reply)["context"], "disc-src");

    // Start a fork whose prompt blocks on `hold`, then drop the client pipes mid-turn.
    let id2 = AttemptIdentity::initial().unwrap();
    let fork_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "run",
            "arguments": {
                "input": "held fork",
                "fork_from": "disc-src",
                "context": "disc-fork",
                "execution_id": id2.execution_id.as_str(),
                "attempt_id": id2.attempt_id.as_str()
            }
        }
    });
    cw.write_all(format!("{fork_req}\n").as_bytes())
        .await
        .unwrap();

    hold.0.notified().await;
    // Close both read and write halves of the client pipe so the reply write hits BrokenPipe.
    drop(lines);
    drop(cw);
    hold.1.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), serve)
        .await
        .expect("serve must terminate after BrokenPipe")
        .unwrap();
    assert!(matches!(result, Err(BridgeError::FrameError)), "{result:?}");
    assert!(
        f.coord
            .session_manager
            .status(&ContextId::parse("disc-src").unwrap())
            .await
            .is_none(),
        "source warm session must be released on BrokenPipe shutdown"
    );
    assert!(
        f.coord
            .session_manager
            .status(&ContextId::parse("disc-fork").unwrap())
            .await
            .is_none(),
        "forked warm session must be released on BrokenPipe shutdown"
    );
    assert!(f.alt.releases.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn mcp_flush_broken_pipe_after_buffered_write_runs_shutdown_and_releases_sessions() {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct FailOnFlushWriter {
        fail_after_writes: usize,
        writes: usize,
        buf: Vec<u8>,
    }

    impl tokio::io::AsyncWrite for FailOnFlushWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.writes += 1;
            self.buf.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.writes >= self.fail_after_writes {
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "flush broken pipe",
                )))
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let f = ParityFixture::new(None);
    let cwd = f.scope.display().to_string();
    let (client_in, server_in) = tokio::io::duplex(64 * 1024);
    let mut cw = client_in;
    // Fail flush on the 3rd reply write (1 = initialize, 2 = seed run, 3 = fork run) while keeping stdin open.
    let writer = FailOnFlushWriter {
        fail_after_writes: 3,
        writes: 0,
        buf: Vec::new(),
    };
    let coord = f.coord.clone();
    let serve = tokio::spawn(async move { bridge_mcp::serve(server_in, writer, coord).await });

    let id1 = AttemptIdentity::initial().unwrap();
    let id2 = AttemptIdentity::initial().unwrap();
    for frame in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run",
                "arguments": {
                    "input": "seed",
                    "context": "flush-src",
                    "agent": "alt",
                    "cwd": cwd,
                    "execution_id": id1.execution_id.as_str(),
                    "attempt_id": id1.attempt_id.as_str()
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run",
                "arguments": {
                    "input": "fork reply fails on flush",
                    "fork_from": "flush-src",
                    "context": "flush-fork",
                    "execution_id": id2.execution_id.as_str(),
                    "attempt_id": id2.attempt_id.as_str()
                }
            }
        }),
    ] {
        cw.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
    }
    // Keep stdin (`cw`) open to prove shutdown triggers on flush error rather than EOF.
    let result = tokio::time::timeout(Duration::from_secs(5), serve)
        .await
        .expect("serve must exit immediately on flush BrokenPipe even with stdin open")
        .unwrap();
    drop(cw);
    assert!(matches!(result, Err(BridgeError::FrameError)), "{result:?}");
    assert!(
        f.coord
            .session_manager
            .status(&ContextId::parse("flush-src").unwrap())
            .await
            .is_none(),
        "source warm session must be released on flush BrokenPipe"
    );
    assert!(
        f.coord
            .session_manager
            .status(&ContextId::parse("flush-fork").unwrap())
            .await
            .is_none(),
        "forked warm session must be released on flush BrokenPipe"
    );
    assert!(f.alt.releases.load(Ordering::SeqCst) >= 2);
}
