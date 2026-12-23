use crate::support::*;
use bridge_core::{accounting::*, ids::*, task_store::TaskStore};
use std::sync::atomic::Ordering;

use bridge_core::{
    domain::{RouteTarget, TaskMeta},
    error::BridgeError,
    ports::RouteDecision,
};
use std::sync::Arc;

impl Fixture {
    pub fn router(&self, fanout: bool) -> axum::Router {
        self.router_with_delegation(fanout, Arc::new(bridge_a2a_outbound::StubDelegation))
    }
    fn router_with_delegation(
        &self,
        fanout: bool,
        delegation: Arc<dyn bridge_core::ports::DelegationPort>,
    ) -> axum::Router {
        struct Route(bool);
        impl RouteDecision for Route {
            fn route_before_default(
                &self,
                meta: &TaskMeta,
            ) -> Result<Option<RouteTarget>, BridgeError> {
                self.route(meta).map(Some)
            }
            fn route(&self, _: &TaskMeta) -> Result<RouteTarget, BridgeError> {
                Ok(if self.0 {
                    RouteTarget::Fanout
                } else {
                    RouteTarget::Local(AgentId::parse("agent")?)
                })
            }
        }
        Arc::new(bridge_a2a_inbound::server::InboundServer::from_coordinator(
            self.coordinator.clone(),
            Arc::new(Route(fanout)),
            Arc::new(bridge_policy::auth::AlwaysGrant),
            "http://localhost",
            delegation,
            "agent",
        ))
        .router()
    }
}

pub async fn request(
    router: axum::Router,
    method: &str,
    owner: &AttemptIdentity,
    context: Option<&str>,
) -> String {
    use tower::ServiceExt;
    let body = serde_json::json!({"jsonrpc":"2.0", "id":1, "method":method, "params":{
        "message":{"text":"go", "taskId":owner.execution_id.as_str(), "contextId":context,
            "metadata":{"a2a-bridge.model":"model", "account_group":"forged", "billing_mode":"subscription", "a2a-bridge.execution_id":owner.execution_id.as_str(), "a2a-bridge.attempt_id":owner.attempt_id.as_str()}}
    }});
    let response = router
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/")
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
pub fn op(context: &str) -> bridge_coordinator::params::OpParams {
    bridge_coordinator::params::OpParams::from_mcp_args(
        &serde_json::json!({"input":"go", "context":context,
        "model":"model", "effort":"high", "mode":"mode"}),
    )
    .unwrap()
}

#[tokio::test]
async fn served_cold_warm_unary_streaming_and_fanout_reopen_exact_actuals() {
    for method in ["SendMessage", "SendStreamingMessage"] {
        for warm in [false, true] {
            let f = Fixture::new();
            let mut owners = Vec::new();
            for _ in 0..2 {
                let owner = AttemptIdentity::initial().unwrap();
                let body = request(f.router(false), method, &owner, warm.then_some("warm")).await;
                assert!(body.contains("answer"), "{body}");
                owners.push(owner);
            }
            {
                let prompts = f.backend.prompts.lock().unwrap();
                assert_eq!(prompts.len(), 2);
                assert_eq!(prompts[0] == prompts[1], warm);
            }
            for owner in owners {
                assert_usage(&f.reopened(Some(&owner)).await, 1, 0);
            }
        }
        let f = Fixture::new();
        let owner = AttemptIdentity::initial().unwrap();
        let body = request(f.router(true), method, &owner, None).await;
        assert!(body.contains("answer"), "{body}");
        assert_usage(&f.reopened(Some(&owner)).await, 1, 0);
    }
}

#[tokio::test]
async fn mcp_run_continue_busy_expired_and_retained_selection() {
    let f = Fixture::new();
    let first = AttemptIdentity::initial().unwrap();
    f.coordinator
        .prompt_with_identity(op("warm"), first.clone())
        .await
        .unwrap();
    let next = AttemptIdentity::initial().unwrap();
    f.coordinator
        .continue_turn_with_identity(op("warm"), next.clone())
        .await
        .unwrap();
    assert_usage(&f.reopened(Some(&first)).await, 1, 0);
    assert_usage(&f.reopened(Some(&next)).await, 1, 0);
    {
        let prompts = f.backend.prompts.lock().unwrap();
        assert_eq!(prompts[0], prompts[1]);
    }
    let ctx = ContextId::parse("warm").unwrap();
    let _busy = f
        .coordinator
        .session_manager
        .checkout_existing_turn(&ctx)
        .await
        .unwrap();
    for (context, error) in [
        ("warm", bridge_core::error::BridgeError::HandleBusy),
        ("expired", bridge_core::error::BridgeError::SessionNotFound),
    ] {
        let owner = AttemptIdentity::initial().unwrap();
        assert!(
            matches!(f.coordinator.continue_turn_with_identity(op(context), owner.clone()).await, Err(e) if e == error)
        );
        let b = f.reopened(Some(&owner)).await;
        assert_eq!((b.attempted, b.dispatched, b.pending), (1, 0, 0));
    }
    assert_eq!(f.backend.prompts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn admitted_configuration_failure_and_unavailable_writer_never_prompt() {
    let f = Fixture::new();
    f.backend.fail_config.store(true, Ordering::SeqCst);
    let owner = AttemptIdentity::initial().unwrap();
    assert!(f
        .coordinator
        .prompt_with_identity(op("bad"), owner.clone())
        .await
        .is_err());
    let b = f.reopened(Some(&owner)).await;
    assert_eq!((b.attempted, b.dispatched, b.pending), (1, 0, 0));
    assert!(f.backend.prompts.lock().unwrap().is_empty());
    let missing = AttemptIdentity::initial().unwrap();
    let mut params = op("missing");
    params.agent = Some(AgentId::parse("missing").unwrap());
    assert!(f
        .coordinator
        .prompt_with_identity(params, missing.clone())
        .await
        .is_err());
    let b = f.reopened(Some(&missing)).await;
    assert_eq!((b.attempted, b.dispatched, b.pending), (1, 0, 0));
    f.backend.fail_config.store(false, Ordering::SeqCst);
    // Poison the admitted sidecar after admission, before the next production entry.
    let path = f.dir.path().join("tasks.sqlite.usage-v1.sqlite");
    std::fs::rename(&path, path.with_extension("old")).unwrap();
    std::fs::write(&path, "foreign").unwrap();
    let body = request(
        f.router(false),
        "SendStreamingMessage",
        &AttemptIdentity::initial().unwrap(),
        None,
    )
    .await;
    assert!(!body.contains("answer"), "{body}");
    assert!(f.backend.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn compaction_usage_has_its_own_scope_and_retained_config() {
    let f = Fixture::new();
    f.coordinator
        .prompt_with_identity(op("warm"), AttemptIdentity::initial().unwrap())
        .await
        .unwrap();
    use tower::ServiceExt;
    let body = serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"SessionCompact", "params":{"contextId":"warm"}});
    let response = f
        .router(false)
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/")
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("compacted"));
    assert_usage(&f.reopened(None).await, 2, 0);
    let rows = f.rows();
    let compact = rows
        .iter()
        .find(|r| r.attribution.attempt_kind == "compaction")
        .unwrap();
    assert_eq!(
        compact.attribution.effective_model.as_deref(),
        Some("model")
    );
    assert_eq!(
        compact.attribution.effective_effort.as_deref(),
        Some("high")
    );
    assert_eq!(compact.attribution.effective_mode.as_deref(), Some("mode"));
    assert_ne!(rows[0].attribution.execution, rows[1].attribution.execution);
    for row in rows {
        assert_ne!(Some(row.id), row.attribution.run_attempt);
    }
}

#[tokio::test]
async fn stopped_consumption_retains_observed_usage_without_completion() {
    let f = Fixture::new();
    f.backend.stall.store(true, Ordering::SeqCst);
    let owner = AttemptIdentity::initial().unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(100),
        f.coordinator
            .prompt_with_identity(op("interrupted"), owner.clone())
    )
    .await
    .is_err());
    assert_usage(&f.reopened(Some(&owner)).await, 1, 1);
}

#[tokio::test]
async fn shared_backend_concurrent_executions_keep_filters_isolated() {
    let f = Fixture::new();
    let a = AttemptIdentity::initial().unwrap();
    let b = AttemptIdentity::initial().unwrap();
    let (x, y) = tokio::join!(
        f.coordinator.prompt_with_identity(op("a"), a.clone()),
        f.coordinator.prompt_with_identity(op("b"), b.clone())
    );
    x.unwrap();
    y.unwrap();
    for owner in [a, b] {
        assert_usage(&f.reopened(Some(&owner)).await, 1, 0);
    }
}

#[tokio::test]
async fn selection_hook_precedes_start_and_preserves_typed_failure() {
    use bridge_core::translator::{settle_usage_preparation_v1, AccountingSelectionV1};
    let f = Fixture::new();
    let owner = AttemptIdentity::initial().unwrap();
    let selection = AccountingSelectionV1::new(
        owner.clone(),
        UsageAttributionV1 {
            agent: "candidate".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(f
        .store
        .usage_summary_v1(&Default::default())
        .await
        .unwrap()
        .buckets
        .is_empty());
    let id = selection.concrete.clone();
    let prepared = selection
        .start(&AccountingV1::new(f.store.clone()))
        .await
        .unwrap();
    let original = bridge_core::error::BridgeError::ConfigMismatch { field: "test" };
    assert!(matches!(
        settle_usage_preparation_v1::<()>(Err(original.into()), Some(prepared)).await,
        Err(bridge_core::translator::AccountingFailureV1 {
            original: bridge_core::error::BridgeError::ConfigMismatch { field: "test" },
            ..
        })
    ));
    let subsequent = AccountingSelectionV1::new(owner.clone(), Default::default()).unwrap();
    assert_eq!(subsequent.owner, owner);
    assert_ne!(subsequent.concrete, id);
    assert!(f.backend.prompts.lock().unwrap().is_empty());
}

fn sql(f: &Fixture, usage: bool, statement: &str) {
    sql_at(f.dir.path(), usage, statement);
}
fn sql_at(root: &std::path::Path, usage: bool, statement: &str) {
    let file = if usage {
        "tasks.sqlite.usage-v1.sqlite"
    } else {
        "tasks.sqlite"
    };
    let conn = rusqlite::Connection::open_with_flags(
        root.join(file),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    if usage {
        conn.execute_batch("PRAGMA journal_mode=PERSIST;").unwrap();
    }
    conn.execute_batch(statement).unwrap();
}

#[tokio::test]
async fn review_bound_followup_uses_the_retained_agent_when_routing_selects_default() {
    use bridge_core::{domain::RegistrySnapshot, ports::AgentRegistry};
    let a = Arc::new(Recording::default());
    let b = Arc::new(Recording::default());
    b.stall.store(true, Ordering::SeqCst);
    let seed = crate::common::single_agent_registry("a", a.clone());
    let entry_a = seed.entry_snapshot(&AgentId::parse("a").unwrap()).unwrap();
    let mut entry_b = (*entry_a).clone();
    entry_b.id = AgentId::parse("b").unwrap();
    let (spawn_a, spawn_b) = (a.clone(), b.clone());
    let registry: Arc<dyn AgentRegistry> = Arc::new(
        bridge_registry::registry::Registry::new(
            RegistrySnapshot {
                billing_identities: vec![],
                default: entry_a.id.clone(),
                entries: vec![(*entry_a).clone(), entry_b],
                allowed_cmds: vec!["test-cmd".into()],
            },
            Arc::new(move |entry| {
                let backend: Arc<dyn bridge_core::ports::AgentBackend> = if entry.id.as_str() == "b"
                {
                    spawn_b.clone()
                } else {
                    spawn_a.clone()
                };
                Box::pin(async move { Ok(backend) })
            }),
        )
        .unwrap(),
    );
    let f = Fixture::with_registry(b.clone(), registry.clone());
    struct Routed(Arc<dyn AgentRegistry>);
    impl RouteDecision for Routed {
        fn route_before_default(
            &self,
            meta: &TaskMeta,
        ) -> Result<Option<RouteTarget>, BridgeError> {
            self.route(meta).map(Some)
        }
        fn route(&self, meta: &TaskMeta) -> Result<RouteTarget, BridgeError> {
            Ok(RouteTarget::Local(
                meta.agent.clone().unwrap_or_else(|| self.0.default_id()),
            ))
        }
    }
    let router = Arc::new(bridge_a2a_inbound::server::InboundServer::from_coordinator(
        f.coordinator.clone(),
        Arc::new(Routed(registry)),
        Arc::new(bridge_policy::auth::AlwaysGrant),
        "http://localhost",
        Arc::new(bridge_a2a_outbound::StubDelegation),
        "local",
    ))
    .router();
    use tower::ServiceExt;
    let owner = AttemptIdentity::initial().unwrap();
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"SendStreamingMessage","params":{"message":{
        "text":"start", "taskId":owner.execution_id.as_str(), "metadata":{"a2a-bridge.agent":"b", "a2a-bridge.execution_id":owner.execution_id.as_str(), "a2a-bridge.attempt_id":owner.attempt_id.as_str()}
    }}});
    let held_response = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/")
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while b.prompts.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    b.stall.store(false, Ordering::SeqCst);
    let text = request(router, "SendStreamingMessage", &owner, None).await;
    assert!(text.contains("answer"), "{text}");
    let rows = f.rows();
    assert_eq!(b.prompts.lock().unwrap().len(), 2);
    assert!(a.prompts.lock().unwrap().is_empty());
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.attribution.agent == "b"));
    let reopened = bridge_store::sqlite::SqliteStore::open_history_read_only(
        &f.dir.path().join("tasks.sqlite"),
    )
    .unwrap();
    let query = |agent: &str| UsageQueryV1 {
        agent: Some(agent.into()),
        execution: Some(owner.execution_id.as_str().into()),
        ..Default::default()
    };
    assert!(reopened
        .usage_summary_v1(&query("a"))
        .await
        .unwrap()
        .buckets
        .is_empty());
    assert_eq!(
        reopened
            .usage_summary_v1(&query("b"))
            .await
            .unwrap()
            .buckets[0]
            .total_tokens
            .reported_sum,
        30
    );
    drop(held_response);
}

#[tokio::test]
async fn review_history_barrier_refusals_settle_or_surface_accounting_failure() {
    for surface in ["mcp", "SendMessage", "fanout"] {
        for fail_settlement in [false, true] {
            let f = Fixture::new();
            let root = f.dir.path().to_owned();
            *f.backend.before_config.lock().unwrap() = Some(Box::new(move || {
                sql_at(&root, false, "CREATE TRIGGER refuse_dispatch BEFORE UPDATE OF prompt_acceptance ON workflow_attempt_summaries WHEN NEW.prompt_acceptance='dispatch_uncertain' BEGIN SELECT RAISE(ABORT, 'dispatch refused'); END;");
                if fail_settlement {
                    sql_at(&root, true, "CREATE TRIGGER refuse_settlement BEFORE UPDATE ON usage_attempts_v1 BEGIN SELECT RAISE(ABORT, 'settlement refused'); END;");
                }
            }));
            let owner = AttemptIdentity::initial().unwrap();
            if surface == "mcp" {
                let error = f
                    .coordinator
                    .prompt_with_identity(op("barrier"), owner.clone())
                    .await
                    .err()
                    .unwrap();
                if fail_settlement {
                    assert_eq!(error, BridgeError::StoreFailure);
                } else {
                    assert!(matches!(
                        error,
                        BridgeError::DurableEvidenceUnavailable { .. }
                    ));
                }
            } else {
                let body =
                    request(f.router(surface == "fanout"), "SendMessage", &owner, None).await;
                let error = if fail_settlement {
                    "store failure"
                } else {
                    "durable evidence unavailable"
                };
                assert!(body.contains(error), "{surface}: {body}");
            }
            let bucket = f.reopened(Some(&owner)).await;
            assert_eq!(
                (bucket.attempted, bucket.dispatched, bucket.pending),
                (1, 0, u64::from(fail_settlement)),
                "{surface}"
            );
            assert!(f.backend.prompts.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn review_fanout_node_filter_retains_exact_local_usage_without_peer_charge() {
    struct Peer;
    #[async_trait::async_trait]
    impl bridge_core::ports::DelegationPort for Peer {
        async fn delegate(
            &self,
            _: &bridge_core::domain::AuthContext,
            _: &TaskId,
            _: Vec<bridge_core::domain::Part>,
        ) -> Result<bridge_core::ports::Delegation, BridgeError> {
            let mut remote = usage();
            remote.terminal.as_mut().unwrap().total_tokens = 900;
            Ok(bridge_core::ports::Delegation {
                events: Box::pin(futures::stream::iter([
                    Ok(bridge_core::translator::Event::usage(remote)),
                    Ok(bridge_core::translator::Event::artifact("remote answer")),
                ])),
                peer_task: tokio::sync::watch::channel(None).1,
            })
        }
        async fn cancel(&self, _: &bridge_core::domain::PeerTaskId) -> Result<(), BridgeError> {
            Ok(())
        }
    }
    let f = Fixture::new();
    let owner = AttemptIdentity::initial().unwrap();
    let body = request(
        f.router_with_delegation(true, Arc::new(Peer)),
        "SendMessage",
        &owner,
        None,
    )
    .await;
    assert!(body.contains("remote answer"), "{body}");
    let store = bridge_store::sqlite::SqliteStore::open_history_read_only(
        &f.dir.path().join("tasks.sqlite"),
    )
    .unwrap();
    for node in ["agent", "peer", "different"] {
        let buckets = store
            .usage_summary_v1(&UsageQueryV1 {
                execution: Some(owner.execution_id.as_str().into()),
                run_attempt: Some(owner.attempt_id.as_str().into()),
                node: Some(node.into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .buckets;
        if node == "agent" {
            assert_eq!(buckets.len(), 1);
            assert_usage(&buckets[0], 1, 0);
        } else {
            assert!(buckets.is_empty());
        }
    }
    assert_eq!(f.rows().len(), 1);
}

#[tokio::test]
async fn review_missing_accounting_envelope_refuses_while_legacy_entries_work() {
    use bridge_core::{ports::AgentBackend, translator::Translator};
    use futures::StreamExt;
    let f = Fixture::new();
    let session = SessionId::parse("missing").unwrap();
    let task = TaskId::parse("missing").unwrap();
    let translator = Translator::for_turn(f.backend.clone(), None);
    assert!(matches!(
        translator
            .run(
                f.backend.as_ref(),
                f.store.as_ref(),
                &bridge_policy::permission::AutoPolicy,
                &task,
                &session,
                vec![]
            )
            .next()
            .await,
        Some(Err(bridge_core::translator::AccountingFailureV1 {
            original: BridgeError::StoreFailure,
            ..
        }))
    ));
    assert!(matches!(
        bridge_coordinator::compact::summarize_collect_accounted(
            f.backend.clone(),
            session.clone(),
            None
        )
        .await,
        Err(BridgeError::StoreFailure)
    ));
    assert!(f.backend.prompts.lock().unwrap().is_empty());
    assert!(
        bridge_coordinator::compact::summarize_collect(f.backend.clone(), session.clone())
            .await
            .unwrap()
            .contains("answer")
    );
    let mut legacy = f.backend.prompt(&session, vec![]).await.unwrap();
    while let Some(update) = legacy.next().await {
        update.unwrap();
    }
    assert_eq!(f.backend.prompts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn review_concurrent_payloads_and_independent_owner_filters_do_not_swap() {
    let f = Fixture::new();
    let a = AttemptIdentity::initial().unwrap();
    let b = AttemptIdentity::initial().unwrap();
    let mut params = op("double");
    params.input = "double".into();
    let (x, y) = tokio::join!(
        f.coordinator.prompt_with_identity(op("a"), a.clone()),
        f.coordinator.prompt_with_identity(params, b.clone())
    );
    x.unwrap();
    y.unwrap();
    let store = bridge_store::sqlite::SqliteStore::open_history_read_only(
        &f.dir.path().join("tasks.sqlite"),
    )
    .unwrap();
    for (owner, total) in [(&a, 15), (&b, 30)] {
        for query in [
            UsageQueryV1 {
                run_attempt: Some(owner.attempt_id.as_str().into()),
                ..Default::default()
            },
            UsageQueryV1 {
                execution: Some(owner.execution_id.as_str().into()),
                ..Default::default()
            },
        ] {
            let summary = store.usage_summary_v1(&query).await.unwrap();
            assert_eq!(summary.buckets[0].total_tokens.reported_sum, total);
            assert_eq!(summary.buckets[0].attempted, 1);
        }
    }
    let mismatched = store
        .usage_summary_v1(&UsageQueryV1 {
            execution: Some(b.execution_id.as_str().into()),
            run_attempt: Some(a.attempt_id.as_str().into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(mismatched.buckets.is_empty());
}

#[tokio::test]
async fn review_served_disconnect_drops_consumption_and_preserves_pending_actuals() {
    let f = Fixture::new();
    f.backend.stall.store(true, Ordering::SeqCst);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = f.router(false);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let owner = AttemptIdentity::initial().unwrap();
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let mut response = client.post(url).header("A2A-Version","1.0").json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"SendStreamingMessage","params":{"message":{"text":"go", "taskId":owner.execution_id.as_str(), "metadata":{"a2a-bridge.model":"model", "account_group":"forged", "billing_mode":"subscription", "a2a-bridge.execution_id":owner.execution_id.as_str(),"a2a-bridge.attempt_id":owner.attempt_id.as_str()}}}})).send().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), response.chunk())
            .await
            .unwrap()
            .unwrap()
            .is_some()
    );
    drop(response);
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !f.backend.stopped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_usage(&f.reopened(Some(&owner)).await, 1, 1);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn review_mcp_transport_run_and_continue_share_session_not_accounting_owner() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let f = Fixture::new();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server);
    let coord = f.coordinator.clone();
    let serving = tokio::spawn(async move {
        bridge_mcp::serve(read, write, coord).await.unwrap();
    });
    let (read, mut write) = tokio::io::split(client);
    let mut lines = tokio::io::BufReader::new(read).lines();
    write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
    lines.next_line().await.unwrap().unwrap();
    for name in ["run", "continue"] {
        let owner = AttemptIdentity::initial().unwrap();
        let request = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":{"input":"go","context":"transport","execution_id":owner.execution_id.as_str(),"attempt_id":owner.attempt_id.as_str()}}});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(response["result"].get("isError").is_none(), "{line}");
        assert!(line.contains("answer"), "{line}");
        assert_usage(&f.reopened(Some(&owner)).await, 1, 0);
    }
    let prompts = f.backend.prompts.lock().unwrap().clone();
    assert_eq!(prompts[0], prompts[1]);
    write.shutdown().await.unwrap();
    drop(write);
    serving.await.unwrap();
}

#[tokio::test]
async fn review_c2_hook_and_typed_outcome_preserve_evidence_and_settlement_error() {
    use bridge_core::{
        diagnostics::*, ports::BackendCleanupDispositionV1, routing::*, translator::*,
    };
    for known in [false, true] {
        for fail_settlement in [false, true] {
            let f = Fixture::new();
            f.store.usage_summary_v1(&Default::default()).await.unwrap();
            let owner = AttemptIdentity::initial().unwrap();
            let selection = AccountingSelectionV1::new(
                owner.clone(),
                UsageAttributionV1 {
                    agent: "candidate".into(),
                    effective_model: Some("selected".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let first_id = selection.concrete.clone();
            let prepared = selection
                .start_with(&AccountingV1::new(f.store.clone()), |selection| {
                    assert!(
                        f.rows().is_empty(),
                        "selection hook must precede accounting start"
                    );
                    assert_eq!(
                        selection.attribution.effective_model.as_deref(),
                        Some("selected")
                    );
                    Ok(())
                })
                .await
                .unwrap();
            if fail_settlement {
                sql(&f,true,"CREATE TRIGGER refuse_settlement BEFORE UPDATE ON usage_attempts_v1 BEGIN SELECT RAISE(ABORT, 'settlement refused'); END;");
            }
            let original = BridgeError::agent_failure(
                FailureDiagnostic::build(
                    FailureDiagnosticInput {
                        failed_phase: DiagnosticPhase::PromptStart,
                        last_completed_phase: Some(DiagnosticPhase::ConfigApply),
                        class: DiagnosticFailureClass::RateLimited,
                        disposition: FailureDisposition::Fatal,
                        code: "provider.rate_limited".into(),
                        summary: "bounded provider failure".into(),
                        causes: vec![],
                        stderr_observed: false,
                        stderr_line_count: 0,
                        stderr_scope: None,
                        stderr_tail: None,
                        stderr_redaction: None,
                        retry_after_ms: Some(1000),
                        reset_at_ms: None,
                        prompt_may_have_been_accepted: !known,
                    },
                    &DiagnosticRedactor::default(),
                )
                .unwrap(),
            );
            let mut failure = AccountingFailureV1::from(original.clone());
            assert_eq!(failure.replay, ReplayEvidenceV1::default());
            assert_eq!(failure.cleanup, BackendCleanupDispositionV1::Unknown);
            if known {
                failure.replay = ReplayEvidenceV1 {
                    prompt_acceptance: ExclusionEvidenceV1::Excluded,
                    effects: ExclusionEvidenceV1::Excluded,
                    cleanup_completed: true,
                };
                failure.cleanup = BackendCleanupDispositionV1::Complete;
            }
            let expected = failure.clone();
            let failure = failure.settle(Some(prepared)).await;
            assert_eq!(failure.original, original);
            assert_eq!(failure.replay, expected.replay);
            assert_eq!(failure.cleanup, expected.cleanup);
            assert_eq!(
                failure.persistence,
                fail_settlement.then_some(BridgeError::StoreFailure)
            );
            assert_eq!(
                failure.surfaced_error(),
                if fail_settlement {
                    BridgeError::StoreFailure
                } else {
                    original
                }
            );
            assert_eq!(f.rows()[0].finalized, !fail_settlement);
            if fail_settlement {
                sql(&f, true, "DROP TRIGGER refuse_settlement;");
            }
            let next = AccountingSelectionV1::new(
                owner.clone(),
                UsageAttributionV1 {
                    agent: "explicit-subsequent".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(next.owner, owner);
            assert_ne!(next.concrete, first_id);
            let next = next
                .start(&AccountingV1::new(f.store.clone()))
                .await
                .unwrap();
            assert_eq!(
                next.attribution().execution.as_deref(),
                Some(owner.execution_id.as_str())
            );
            assert_eq!(
                next.attribution().run_attempt.as_deref(),
                Some(owner.attempt_id.as_str())
            );
            assert!(next
                .reject_preparation(BridgeError::StoreFailure)
                .await
                .persistence
                .is_none());
            assert_eq!(f.rows().len(), 2);
            assert!(f.backend.prompts.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn compaction_claim_rejects_stale_agent_handle_and_config_without_expiry() {
    use bridge_core::{domain::*, translator::*};
    for change in ["agent", "handle", "model", "unchanged", "busy"] {
        let backend = Arc::new(Recording::default());
        let registry = crate::common::single_agent_registry("agent", backend.clone());
        let a = AgentId::parse("agent").unwrap();
        let entry = (*registry.entry_snapshot(&a).unwrap()).clone();
        let mut other = entry.clone();
        other.id = AgentId::parse("b").unwrap();
        registry
            .apply(RegistrySnapshot {
                billing_identities: vec![],
                default: a.clone(),
                entries: vec![entry, other],
                allowed_cmds: vec!["test-cmd".into()],
            })
            .await
            .unwrap();
        let f = Fixture::with_registry(backend, registry);
        let sm = &f.coordinator.session_manager;
        let ctx = ContextId::parse("compact-claim").unwrap();
        let m1 = Some(AgentOverride {
            model: Some("M1".into()),
            ..Default::default()
        });
        let first = sm
            .checkout_turn(&ctx, a.clone(), m1.clone(), None)
            .await
            .unwrap();
        sm.finish_turn(&ctx, first.generation, &first.op).await;
        let snapshot = sm.compaction_snapshot(&ctx).await;
        let selected = snapshot.as_ref().unwrap();
        let mut usage = f
            .coordinator
            .prepare_usage_selection(
                AttemptIdentity::initial().unwrap(),
                selected.agent.as_str().into(),
                Some(selected.config.clone()),
                "compaction",
                None,
            )
            .await
            .unwrap();
        // Deterministic interleaving: preparation has persisted, but the claim has not run.
        match change {
            "agent" | "handle" => {
                sm.release(&ctx).await;
                let agent = if change == "agent" {
                    AgentId::parse("b").unwrap()
                } else {
                    a.clone()
                };
                let next = sm
                    .checkout_turn(&ctx, agent, m1.clone(), None)
                    .await
                    .unwrap();
                sm.finish_turn(&ctx, next.generation, &next.op).await;
            }
            "model" => {
                let next = sm
                    .checkout_turn(
                        &ctx,
                        a.clone(),
                        Some(AgentOverride {
                            model: Some("M2".into()),
                            ..Default::default()
                        }),
                        None,
                    )
                    .await
                    .unwrap();
                sm.finish_turn(&ctx, next.generation, &next.op).await;
            }
            "busy" => {
                sm.checkout_existing_turn(&ctx).await.unwrap();
            }
            _ => {}
        }
        let current = sm.compaction_snapshot(&ctx).await;
        let releases = f.backend.releases.lock().unwrap().len();
        let result = sm
            .compact_session_prepared(&ctx, &snapshot, |backend, session| {
                bridge_coordinator::compact::summarize_collect_accounted(
                    backend,
                    session,
                    usage.take(),
                )
            })
            .await;
        let result = settle_usage_preparation_v1(result.map_err(Into::into), usage).await;
        let row = &f.rows()[0];
        assert!(row.finalized);
        assert_eq!(row.dispatched, change == "unchanged");
        assert_eq!(
            f.backend.prompts.lock().unwrap().len(),
            usize::from(change == "unchanged")
        );
        if change == "unchanged" {
            assert!(result.is_ok());
        } else {
            assert_eq!(
                result.err().unwrap().original,
                if change == "busy" {
                    BridgeError::HandleBusy
                } else {
                    BridgeError::ConfigMismatch {
                        field: "accounting selection",
                    }
                }
            );
            assert_eq!(sm.compaction_snapshot(&ctx).await, current);
            assert_eq!(f.backend.releases.lock().unwrap().len(), releases);
            assert_eq!(
                sm.status(&ctx).await.unwrap().state,
                if change == "busy" { "running" } else { "idle" }
            );
        }
    }
}

#[tokio::test]
async fn production_preparation_outcomes_keep_typed_cause_and_persistence_separate() {
    use bridge_core::{ports::BackendCleanupDispositionV1, routing::*, translator::*};
    for mcp in [false, true] {
        for known in [false, true] {
            for rejected in [false, true] {
                let f = Fixture::new();
                f.store.usage_summary_v1(&Default::default()).await.unwrap();
                if rejected {
                    sql(&f, true, "CREATE TRIGGER refuse_settlement BEFORE UPDATE ON usage_attempts_v1 BEGIN SELECT RAISE(ABORT, 'settlement refused'); END;");
                }
                let original = BridgeError::ConfigMismatch {
                    field: "distinctive configuration failure",
                };
                let failure = if mcp {
                    *f.backend.config_error.lock().unwrap() = Some(original.clone());
                    f.coordinator
                        .prompt_with_identity_outcome(
                            op("failed-config"),
                            AttemptIdentity::initial().unwrap(),
                        )
                        .await
                        .err()
                        .unwrap()
                } else {
                    let prepared = f
                        .coordinator
                        .prepare_usage_selection(
                            AttemptIdentity::initial().unwrap(),
                            "candidate".into(),
                            None,
                            "direct",
                            None,
                        )
                        .await
                        .unwrap();
                    let mut failure = AccountingFailureV1::from(original.clone());
                    if known {
                        failure.replay = ReplayEvidenceV1 {
                            prompt_acceptance: ExclusionEvidenceV1::Excluded,
                            effects: ExclusionEvidenceV1::Excluded,
                            cleanup_completed: true,
                        };
                        failure.cleanup = BackendCleanupDispositionV1::Complete;
                    }
                    let expected = failure.clone();
                    let failure = settle_usage_preparation_v1::<()>(Err(failure), prepared)
                        .await
                        .err()
                        .unwrap();
                    assert_eq!(failure.replay, expected.replay);
                    assert_eq!(failure.cleanup, expected.cleanup);
                    failure
                };
                if mcp {
                    assert_eq!(failure.replay, ReplayEvidenceV1::default());
                    assert_eq!(failure.cleanup, BackendCleanupDispositionV1::Unknown);
                }
                assert_eq!(failure.original, original);
                assert_eq!(
                    failure.persistence,
                    rejected.then_some(BridgeError::StoreFailure)
                );
                assert_eq!(
                    failure.surfaced_error(),
                    if rejected {
                        BridgeError::StoreFailure
                    } else {
                        original
                    }
                );
                assert_eq!(f.rows()[0].finalized, !rejected);
                assert!(!f.rows()[0].dispatched);
                assert!(f.backend.prompts.lock().unwrap().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn billing_change_after_start_does_not_relabel_reopened_rows() {
    use bridge_core::translator::AccountingSelectionV1;
    let f = Fixture::new();
    let owner = AttemptIdentity::initial().unwrap();
    let mut accounting = billing_accounting(f.store.clone());
    let attribution = UsageAttributionV1 {
        agent: "agent".into(),
        effective_model: Some("model".into()),
        ..Default::default()
    };
    let old = AccountingSelectionV1::new(owner.clone(), attribution.clone())
        .unwrap()
        .start(&accounting)
        .await
        .unwrap();
    let expected = old.attribution().clone();
    accounting.billing = None;
    old.into_attempt().preparation_failed().await.unwrap();
    let next = AccountingSelectionV1::new(owner, attribution)
        .unwrap()
        .start(&accounting)
        .await
        .unwrap();
    assert!(next.attribution().billing.is_none());
    next.into_attempt().preparation_failed().await.unwrap();
    let rows = f.rows();
    assert_eq!(rows.len(), 2);
    let old = rows
        .iter()
        .find(|r| r.attribution.billing.is_some())
        .unwrap();
    assert_eq!(old.attribution, expected);
    assert_billing(old);
    assert!(rows.iter().all(|r| r.finalized && !r.dispatched));
}

#[tokio::test]
async fn direct_cold_and_warm_accounting_and_backend_never_skew_across_replacing_reload() {
    use axum::{body::Body, http::Request};
    use bridge_core::accounting::{AccountingV1, BillingIdentityProviderV1, UsageAttemptV1};
    use bridge_core::domain::{AgentEntry, AgentKind, Part, RegistrySnapshot};
    use bridge_core::harvest::*;
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendResourceFlightV1, BackendStream, Update,
    };
    use bridge_core::routing::{BillingIdentityV1, BillingModeV1};
    use bridge_core::task_store::{
        ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus, TaskStore,
    };
    use bridge_registry::registry::Registry;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use std::time::Duration;
    use tower::ServiceExt;

    struct GenerationBackend {
        tag: &'static str,
        executed: Arc<Mutex<Vec<&'static str>>>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for GenerationBackend {
        async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
            self.executed.lock().unwrap().push(self.tag);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(Update::Text(format!("from-{}", self.tag))),
                Ok(Update::done("end_turn")),
            ])))
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct RegistryBackedBilling(Arc<Registry>);
    impl BillingIdentityProviderV1 for RegistryBackedBilling {
        fn identity(
            &self,
            agent: &str,
            model: Option<&str>,
        ) -> Option<bridge_core::accounting::BillingIdentityV1> {
            self.0
                .billing_snapshot()
                .and_then(|snap| snap.identity(agent, model))
        }
        fn accepts_registry_snapshot(&self) -> bool {
            true
        }
    }

    /// Triggers a replacing reload inside `start_usage_attempt_v1` (between accounting
    /// start and backend resolution) once armed — the exact Issue #212 interleaving window.
    struct ReloadOnStartStore {
        inner: Arc<bridge_store::sqlite::SqliteStore>,
        registry: Arc<Registry>,
        next_snapshot: Mutex<Option<RegistrySnapshot>>,
        armed: AtomicBool,
    }
    #[async_trait::async_trait]
    impl HarvestAuditStore for ReloadOnStartStore {
        async fn commit_bundle(
            &self,
            _raw: HarvestRawRecordV1,
            _decision: HarvestSanitizationDecisionV1,
        ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
            unreachable!()
        }
        async fn get_by_audit_id(
            &self,
            _audit_id: &str,
        ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            unreachable!()
        }
        async fn get_by_attempt_key(
            &self,
            _run_id: &str,
            _node_id: &str,
            _attempt_id: u32,
            _turn_id: &str,
        ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            unreachable!()
        }
        async fn list_by_task_id(
            &self,
            _task_id: &str,
            _after_audit_id: Option<&str>,
            _limit: u32,
        ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            unreachable!()
        }
    }
    #[async_trait::async_trait]
    impl TaskStore for ReloadOnStartStore {
        async fn start_usage_attempt_v1(&self, row: &UsageAttemptV1) -> Result<(), BridgeError> {
            self.inner.start_usage_attempt_v1(row).await?;
            if self.armed.swap(false, Ordering::SeqCst) {
                let snap = self.next_snapshot.lock().unwrap().take();
                if let Some(snap) = snap {
                    self.registry.apply(snap).await.unwrap();
                }
            }
            Ok(())
        }
        async fn update_usage_attempt_v1(
            &self,
            id: &str,
            dispatched: bool,
            usage: Option<bridge_core::orch::UsageSnapshot>,
            finalized: bool,
        ) -> Result<(), BridgeError> {
            self.inner
                .update_usage_attempt_v1(id, dispatched, usage, finalized)
                .await
        }
        async fn update_usage_attempt_with_resolved_model_v1(
            &self,
            id: &str,
            dispatched: bool,
            usage: Option<bridge_core::orch::UsageSnapshot>,
            finalized: bool,
            resolved_raw_model: Option<&str>,
        ) -> Result<(), BridgeError> {
            self.inner
                .update_usage_attempt_with_resolved_model_v1(
                    id,
                    dispatched,
                    usage,
                    finalized,
                    resolved_raw_model,
                )
                .await
        }
        async fn usage_summary_v1(
            &self,
            query: &bridge_core::accounting::UsageQueryV1,
        ) -> Result<bridge_core::accounting::UsageSummaryV1, BridgeError> {
            self.inner.usage_summary_v1(query).await
        }
        async fn create(&self, _rec: &TaskRecord) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn set_terminal(
            &self,
            _id: &TaskId,
            _status: TaskRecordStatus,
            _result: Option<&str>,
            _error: Option<&str>,
            _updated_ms: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn get(&self, _id: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn list(&self, _limit: usize) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn sweep_interrupted(&self, _updated_ms: i64) -> Result<u64, BridgeError> {
            unreachable!()
        }
        async fn cancel_if_working(
            &self,
            _id: &TaskId,
            _updated_ms: i64,
        ) -> Result<bool, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint(
            &self,
            _task: &TaskId,
            _node: &NodeId,
            _output: &str,
            _ok: bool,
            _ts: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn node_checkpoints(
            &self,
            _task: &TaskId,
        ) -> Result<
            Vec<(
                NodeId,
                String,
                bool,
                Option<bridge_core::orch::UsageSnapshot>,
            )>,
            BridgeError,
        > {
            unreachable!()
        }
        async fn claim_resume_attempt(
            &self,
            _task: &TaskId,
            _cap: u32,
            _now_ms: i64,
        ) -> Result<ResumeClaim, BridgeError> {
            unreachable!()
        }
        async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn record_node_started(
            &self,
            _task: &TaskId,
            _node: &NodeId,
            _operation_id: &OperationId,
            _ts: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint_sequenced(
            &self,
            _task: &TaskId,
            _node: &NodeId,
            _operation_id: &OperationId,
            _output: &str,
            _ok: bool,
            _ts: i64,
            _usage: Option<&bridge_core::orch::UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn set_terminal_sequenced(
            &self,
            _task: &TaskId,
            _operation_id: &OperationId,
            _status: TaskRecordStatus,
            _result: Option<&str>,
            _error: Option<&str>,
            _ts: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn journal_from(
            &self,
            _task: &TaskId,
            _after_seq: i64,
        ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
            unreachable!()
        }
        async fn progress_snapshot(
            &self,
            _task: &TaskId,
        ) -> Result<TaskProgressSnapshot, BridgeError> {
            unreachable!()
        }
    }

    struct LocalRoute;
    impl RouteDecision for LocalRoute {
        fn route_before_default(
            &self,
            meta: &TaskMeta,
        ) -> Result<Option<RouteTarget>, BridgeError> {
            self.route(meta).map(Some)
        }
        fn route(&self, _: &TaskMeta) -> Result<RouteTarget, BridgeError> {
            Ok(RouteTarget::Local(AgentId::parse("agent")?))
        }
    }

    let make_snap = |auth: &str, group: &str| {
        let agent_id = AgentId::parse("agent").unwrap();
        let e = AgentEntry {
            id: agent_id.clone(),
            cmd: Some("bin".into()),
            base_url: None,
            api_key_env: None,
            args: vec![],
            kind: AgentKind::Acp,
            model_provider: None,
            model: Some("m".into()),
            effort: None,
            mode: None,
            preflight: false,
            fallback_models: vec![],
            cwd: None,
            session_cwd: None,
            sandbox: None,
            watchdog: None,
            liveness: None,
            auth_method: Some(auth.into()),
            pre_authenticated: false,
            host_fallback_eligible: false,
            rename_new_sessions: false,
            name: Some("agent".into()),
            description: None,
            tags: vec![],
            version: None,
            mcp: vec![],
            mcp_delivery: Default::default(),
            extensions: Default::default(),
        };
        RegistrySnapshot {
            default: agent_id.clone(),
            entries: vec![e],
            allowed_cmds: vec!["bin".into()],
            billing_identities: vec![BillingIdentityV1 {
                agent: agent_id,
                effective_model: "m".into(),
                billing_mode: BillingModeV1::Metered,
                account_group: group.into(),
            }],
        }
    };

    for warm in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tasks.sqlite");
        let sqlite =
            Arc::new(bridge_store::sqlite::SqliteStore::open_shared_history(&db_path).unwrap());
        let executed = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let spawn: bridge_registry::registry::ObservedSpawnFn = {
            let executed = Arc::clone(&executed);
            Arc::new(move |entry, _| {
                let tag: &'static str = match entry.auth_method.as_deref() {
                    Some("auth-a") => "gen-a",
                    Some("auth-b") => "gen-b",
                    _ => "other",
                };
                let executed = Arc::clone(&executed);
                Box::pin(async move {
                    Ok(Arc::new(GenerationBackend { tag, executed }) as Arc<dyn AgentBackend>)
                })
            })
        };
        let registry =
            Arc::new(Registry::new_observed(make_snap("auth-a", "acct-a"), spawn).unwrap());
        let accounting_store = Arc::new(ReloadOnStartStore {
            inner: Arc::clone(&sqlite),
            registry: Arc::clone(&registry),
            next_snapshot: Mutex::new(Some(make_snap("auth-b", "acct-b"))),
            armed: AtomicBool::new(true),
        });
        let mut accounting = AccountingV1::new(accounting_store);
        accounting.billing = Some(Arc::new(RegistryBackedBilling(Arc::clone(&registry))));

        let reg_trait: Arc<dyn AgentRegistry> = registry.clone();
        let manager = Arc::new(bridge_coordinator::session_manager::SessionManager::new(
            Arc::clone(&reg_trait),
            Duration::from_secs(3600),
        ));
        let coordinator = Arc::new(
            bridge_coordinator::Coordinator::new(
                manager,
                None,
                Arc::new(std::collections::HashMap::new()),
                sqlite.clone(),
                sqlite.clone(),
                Arc::new(bridge_policy::permission::AutoPolicy),
                reg_trait,
                Arc::new(bridge_coordinator::clock::SystemClock),
                None,
                Some(bridge_coordinator::batch::BatchRuntime::new_noop(1, 1)),
                Arc::new(bridge_observ::NoopObserver),
                3,
            )
            .with_workflow_history(Ok(sqlite.clone()))
            .with_accounting(accounting),
        );
        let app = Arc::new(bridge_a2a_inbound::server::InboundServer::from_coordinator(
            coordinator,
            Arc::new(LocalRoute),
            Arc::new(bridge_policy::auth::AlwaysGrant),
            "http://localhost",
            Arc::new(bridge_a2a_outbound::StubDelegation),
            "agent",
        ))
        .router();

        let send = |body: serde_json::Value| {
            let app = app.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };

        // Turn 1: starts under gen A; reload to gen B fires INSIDE `start_usage_attempt_v1`
        // before backend resolution runs. Must execute gen-a AND record acct-a.
        let owner1 = AttemptIdentity::initial().unwrap();
        let mut msg1 = serde_json::json!({
            "text": "first",
            "taskId": owner1.execution_id.as_str(),
            "metadata": {
                "a2a-bridge.execution_id": owner1.execution_id.as_str(),
                "a2a-bridge.attempt_id": owner1.attempt_id.as_str()
            }
        });
        if warm {
            msg1["contextId"] = serde_json::json!("ctx-reload-skew");
        }
        let resp1 = send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendMessage",
            "params": { "message": msg1 }
        }))
        .await;
        assert_eq!(resp1["result"]["artifact"]["text"], "from-gen-a", "{resp1}");
        assert_eq!(executed.lock().unwrap().as_slice(), &["gen-a"]);

        let read_rows = || -> Vec<UsageAttemptV1> {
            let conn = rusqlite::Connection::open(db_path.with_extension("sqlite.usage-v1.sqlite"))
                .unwrap();
            let mut stmt = conn
                .prepare("SELECT record_json FROM usage_attempts_v1 ORDER BY rowid")
                .unwrap();
            stmt.query_map([], |r| {
                let s: String = r.get(0)?;
                Ok(serde_json::from_str(&s).unwrap())
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        let rows = read_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]
                .attribution
                .billing
                .as_ref()
                .map(|b| b.account_group.as_str()),
            Some("acct-a"),
            "gen-a execution must be billed to acct-a (warm={warm})"
        );

        if warm {
            // Follow-up on the gen-a warm context after replacing reload must refuse SessionExpired
            // rather than running gen-a backend under gen-b billing.
            let owner_stale = AttemptIdentity::initial().unwrap();
            let resp_stale = send(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "SendMessage",
                "params": {
                    "message": {
                        "text": "stale",
                        "taskId": owner_stale.execution_id.as_str(),
                        "contextId": "ctx-reload-skew",
                        "metadata": {
                            "a2a-bridge.execution_id": owner_stale.execution_id.as_str(),
                            "a2a-bridge.attempt_id": owner_stale.attempt_id.as_str()
                        }
                    }
                }
            }))
            .await;
            assert!(
                resp_stale.get("error").is_some(),
                "retired warm context must refuse after replacing reload: {resp_stale}"
            );
            assert_eq!(executed.lock().unwrap().as_slice(), &["gen-a"]);
        }

        // Subsequent cold turn executes gen-b and bills acct-b.
        let owner2 = AttemptIdentity::initial().unwrap();
        let resp2 = send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "SendMessage",
            "params": {
                "message": {
                    "text": "second",
                    "taskId": owner2.execution_id.as_str(),
                    "metadata": {
                        "a2a-bridge.execution_id": owner2.execution_id.as_str(),
                        "a2a-bridge.attempt_id": owner2.attempt_id.as_str()
                    }
                }
            }
        }))
        .await;
        assert_eq!(resp2["result"]["artifact"]["text"], "from-gen-b", "{resp2}");
        assert_eq!(executed.lock().unwrap().as_slice(), &["gen-a", "gen-b"]);
        let rows = read_rows();
        let last = rows.last().unwrap();
        assert_eq!(
            last.attribution
                .billing
                .as_ref()
                .map(|b| b.account_group.as_str()),
            Some("acct-b"),
            "gen-b execution must be billed to acct-b (warm={warm})"
        );
    }
}

#[tokio::test]
async fn compaction_bound_warm_fork_and_handoff_refuse_reload_skew_and_admission_drift() {
    use bridge_core::accounting::{AccountingV1, BillingIdentityProviderV1};
    use bridge_core::domain::{AgentEntry, AgentKind, Part, RegistrySnapshot};
    use bridge_core::error::ForkRefusal;
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendResourceFlightV1, BackendStream, Update,
    };
    use bridge_core::routing::{BillingIdentityV1, BillingModeV1};
    use bridge_registry::registry::Registry;
    use std::sync::Mutex;
    use std::time::Duration;

    type ConfigureGate = Arc<Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>;

    struct ForkableGenBackend {
        tag: &'static str,
        prompts: Arc<Mutex<Vec<&'static str>>>,
        forks: Arc<std::sync::atomic::AtomicUsize>,
        configure_gate: ConfigureGate,
    }
    #[async_trait::async_trait]
    impl AgentBackend for ForkableGenBackend {
        async fn configure_session(
            &self,
            _: &SessionId,
            _: &bridge_core::domain::SessionSpec,
        ) -> Result<(), BridgeError> {
            let gate = self.configure_gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        }
        async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
            self.prompts.lock().unwrap().push(self.tag);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(Update::Text(format!("from-{}", self.tag))),
                Ok(Update::done("end_turn")),
            ])))
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn reconcile_config(
            &self,
            _: &SessionId,
            _: &bridge_core::domain::SessionSpec,
        ) -> Result<bridge_core::orch::ReconcileOutcome, BridgeError> {
            Ok(bridge_core::orch::ReconcileOutcome::Applied)
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        fn fork_support(&self) -> Result<(), ForkRefusal> {
            Ok(())
        }
        async fn fork_session(&self, _: &SessionId, _: &SessionId) -> Result<(), BridgeError> {
            self.forks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    let make_entry = |id: &str, auth: &str, mode: Option<&str>| AgentEntry {
        id: AgentId::parse(id).unwrap(),
        cmd: Some("bin".into()),
        base_url: None,
        api_key_env: None,
        args: vec![],
        kind: AgentKind::Acp,
        model_provider: None,
        model: Some("m".into()),
        effort: None,
        mode: mode.map(str::to_owned),
        preflight: false,
        fallback_models: vec![],
        cwd: None,
        session_cwd: None,
        sandbox: None,
        watchdog: None,
        liveness: None,
        auth_method: Some(auth.into()),
        pre_authenticated: false,
        host_fallback_eligible: false,
        rename_new_sessions: false,
        name: Some(id.to_owned()),
        description: None,
        tags: vec![],
        version: None,
        mcp: vec![],
        mcp_delivery: Default::default(),
        extensions: Default::default(),
    };
    let make_snap = |auth: &str, group: &str, mode: Option<&str>| RegistrySnapshot {
        default: AgentId::parse("agent").unwrap(),
        entries: vec![
            make_entry("agent", auth, mode),
            make_entry("target", auth, mode),
        ],
        allowed_cmds: vec!["bin".into()],
        billing_identities: vec![
            BillingIdentityV1 {
                agent: AgentId::parse("agent").unwrap(),
                effective_model: "m".into(),
                billing_mode: BillingModeV1::Metered,
                account_group: group.into(),
            },
            BillingIdentityV1 {
                agent: AgentId::parse("target").unwrap(),
                effective_model: "m".into(),
                billing_mode: BillingModeV1::Metered,
                account_group: group.into(),
            },
        ],
    };

    let prompts = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let configure_gate: ConfigureGate = Arc::new(Mutex::new(None));
    let spawn: bridge_registry::registry::ObservedSpawnFn = {
        let prompts = Arc::clone(&prompts);
        let forks = Arc::clone(&forks);
        let configure_gate = Arc::clone(&configure_gate);
        Arc::new(move |entry, _| {
            let tag: &'static str = match entry.auth_method.as_deref() {
                Some("auth-a") => "gen-a",
                Some("auth-b") => "gen-b",
                _ => "other",
            };
            let prompts = Arc::clone(&prompts);
            let forks = Arc::clone(&forks);
            let configure_gate = Arc::clone(&configure_gate);
            Box::pin(async move {
                Ok(Arc::new(ForkableGenBackend {
                    tag,
                    prompts,
                    forks,
                    configure_gate,
                }) as Arc<dyn AgentBackend>)
            })
        })
    };

    let registry = Arc::new(
        Registry::new_observed(make_snap("auth-a", "acct-a", Some("plan")), spawn).unwrap(),
    );
    let reg_trait: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(bridge_coordinator::session_manager::SessionManager::new(
        Arc::clone(&reg_trait),
        Duration::from_secs(3600),
    ));
    let agent = AgentId::parse("agent").unwrap();
    let target = AgentId::parse("target").unwrap();
    let new_obs = || {
        Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default())
            as Arc<dyn bridge_core::ports::DiagnosticObserver>
    };

    // 1. Handoff mode-only reload after planning must refuse BEFORE checkout sends any transcript.
    let src_ctx = ContextId::parse("ctx-handoff-src").unwrap();
    let dst_ctx = ContextId::parse("ctx-handoff-dst").unwrap();
    let caller = bridge_core::ids::CallerId::parse("caller-1").unwrap();
    let t = sm
        .checkout_turn(&src_ctx, agent.clone(), None, None)
        .await
        .unwrap();
    let history_log = sm
        .transcript(
            &caller,
            Some(&bridge_core::permission::TurnMeta {
                context_id: src_ctx.clone(),
                op: t.op.clone(),
                generation: t.generation.get(),
                turn_id: TurnId::parse("handoff-turn-1").unwrap(),
                requested_mode: bridge_core::attestation::HarvestSanitizationMode::Off,
                prefix_attestation_request: Default::default(),
                liveness: Default::default(),
            }),
        )
        .await;
    assert!(history_log.is_some());
    let mem_store = bridge_store::sqlite::SqliteStore::open_in_memory().unwrap();
    let seed_task = TaskId::parse("handoff-seed-task").unwrap();
    let mut seed_stream = bridge_core::translator::Translator::new()
        .with_transcript(history_log)
        .run(
            t.backend.as_ref(),
            &mem_store,
            &bridge_policy::permission::AutoPolicy,
            &seed_task,
            &t.session,
            vec![bridge_core::domain::Part { text: "hi".into() }],
        );
    while futures::StreamExt::next(&mut seed_stream).await.is_some() {}
    sm.finish_turn(&src_ctx, t.generation, &t.op).await;
    prompts.lock().unwrap().clear();
    let plan = sm
        .plan_handoff(&caller, &src_ctx, &dst_ctx, &target, None, None)
        .await
        .unwrap();
    assert_eq!(
        plan.billing_snapshot()
            .and_then(|s| s.identity("target", Some("m")))
            .map(|b| b.account_group),
        Some("acct-a".into())
    );
    // Config-only mode change on target (same slot, new Arc<AgentEntry>).
    registry
        .apply(make_snap("auth-a", "acct-a", Some("write")))
        .await
        .unwrap();
    assert!(
        sm.checkout_handoff(plan, new_obs()).await.is_err(),
        "mode-only reload after plan_handoff must refuse handoff"
    );
    assert!(prompts.lock().unwrap().is_empty());

    // 2. Compaction after replacing reload must refuse SessionExpired with zero summarize calls.
    let compact_ctx = ContextId::parse("ctx-compact").unwrap();
    let t = sm
        .checkout_turn(&compact_ctx, agent.clone(), None, None)
        .await
        .unwrap();
    sm.finish_turn(&compact_ctx, t.generation, &t.op).await;
    let snap_before = sm.compaction_snapshot(&compact_ctx).await;

    // Also capture a fresh gen-A bound entry and a pinned gen-A fork selection before reload.
    let fresh_ctx = ContextId::parse("ctx-fresh-race").unwrap();
    let bound_a = registry.bind_entry_use(&agent).unwrap();
    let fork_src_ctx = ContextId::parse("ctx-fork-src").unwrap();
    let t = sm
        .checkout_turn(&fork_src_ctx, agent.clone(), None, None)
        .await
        .unwrap();
    sm.finish_turn(&fork_src_ctx, t.generation, &t.op).await;
    let pinned_fork = sm
        .fork_selection(&fork_src_ctx, None)
        .await
        .unwrap()
        .expect("gen-a fork selection");

    // Replacing reload: auth-a/acct-a -> auth-b/acct-b (same model/mode).
    registry
        .apply(make_snap("auth-b", "acct-b", Some("write")))
        .await
        .unwrap();

    // Compaction snapshot and compact_session_prepared BOTH refuse SessionExpired with 0 calls.
    assert!(matches!(
        sm.compaction_snapshot_with_billing(&compact_ctx).await,
        Err(BridgeError::SessionExpired)
    ));
    let mut summarize_called = false;
    let compact_res = sm
        .compact_session_prepared(&compact_ctx, &snap_before, |_, _| {
            summarize_called = true;
            async { Ok("summary".into()) }
        })
        .await;
    assert!(
        matches!(compact_res, Err(BridgeError::SessionExpired)),
        "compaction on retired handle must refuse SessionExpired, got {compact_res:?}"
    );
    assert!(!summarize_called, "retired handle must never be summarized");

    // 3. Fresh warm bound checkout must refuse if a concurrent gen-B request created the handle.
    let t_b = sm
        .checkout_turn(&fresh_ctx, agent.clone(), None, None)
        .await
        .unwrap();
    sm.finish_turn(&fresh_ctx, t_b.generation, &t_b.op).await;
    let bound_res = sm
        .checkout_bound_turn_observed(&fresh_ctx, &bound_a, None, None, new_obs())
        .await;
    assert!(
        matches!(bound_res, Err(BridgeError::SessionExpired)),
        "gen-a bound checkout must refuse concurrently-created gen-b handle, got {:?}",
        bound_res.err()
    );

    // 4. Pinned fork selection must refuse if source was released and recreated on gen B.
    sm.release(&fork_src_ctx).await;
    let t_b_src = sm
        .checkout_turn(&fork_src_ctx, agent.clone(), None, None)
        .await
        .unwrap();
    sm.finish_turn(&fork_src_ctx, t_b_src.generation, &t_b_src.op)
        .await;
    let fork_dst = ContextId::parse("ctx-fork-dst").unwrap();
    let fork_res = sm
        .checkout_fork_turn_pinned_observed(
            &fork_src_ctx,
            &fork_dst,
            agent.clone(),
            None,
            None,
            new_obs(),
            Some(&pinned_fork),
        )
        .await;
    assert!(
        matches!(
            fork_res,
            Err(BridgeError::ForkRefused {
                reason: ForkRefusal::SourceExpired
            })
        ),
        "pinned fork must refuse recreated gen-b source, got {:?}",
        fork_res.err()
    );
    // 5. Pinned fork selection must refuse if the same source is reconciled in-place to a new model
    //    between `fork_selection` and checkout, with zero `fork_session` calls.
    let reconcile_src_ctx = ContextId::parse("ctx-fork-reconcile-src").unwrap();
    let t_src = sm
        .checkout_turn(&reconcile_src_ctx, agent.clone(), None, None)
        .await
        .unwrap();
    sm.finish_turn(&reconcile_src_ctx, t_src.generation, &t_src.op)
        .await;
    let pinned_before_reconcile = sm
        .fork_selection(&reconcile_src_ctx, None)
        .await
        .unwrap()
        .expect("fork selection before reconcile");
    // Reconcile source in place from model "m" to "m-reconciled" (same handle, generation, slot).
    let t_reconciled = sm
        .checkout_turn(
            &reconcile_src_ctx,
            agent.clone(),
            Some(bridge_core::domain::AgentOverride {
                model: Some("m-reconciled".into()),
                effort: None,
                mode: None,
            }),
            None,
        )
        .await
        .unwrap();
    sm.finish_turn(
        &reconcile_src_ctx,
        t_reconciled.generation,
        &t_reconciled.op,
    )
    .await;
    let fork_reconcile_dst = ContextId::parse("ctx-fork-reconcile-dst").unwrap();
    let fork_reconcile_res = sm
        .checkout_fork_turn_pinned_observed(
            &reconcile_src_ctx,
            &fork_reconcile_dst,
            agent.clone(),
            None,
            None,
            new_obs(),
            Some(&pinned_before_reconcile),
        )
        .await;
    assert!(
        matches!(
            fork_reconcile_res,
            Err(BridgeError::ForkRefused {
                reason: ForkRefusal::SourceExpired
            })
        ),
        "pinned fork must refuse in-place reconciled source before fork_session, got {:?}",
        fork_reconcile_res.err()
    );
    assert_eq!(
        forks.load(Ordering::SeqCst),
        0,
        "refused fork must never call fork_session"
    );

    // 6. Reconciling the source in-place WHILE target `configure_session` is paused must ALSO
    //    refuse `SourceExpired` before `fork_session` is called.
    let setup_pin = sm
        .fork_selection(&reconcile_src_ctx, None)
        .await
        .unwrap()
        .expect("fork selection before target configure_session");
    let cfg_entered = Arc::new(tokio::sync::Notify::new());
    let cfg_release = Arc::new(tokio::sync::Notify::new());
    *configure_gate.lock().unwrap() = Some((Arc::clone(&cfg_entered), Arc::clone(&cfg_release)));
    let fork_setup_dst = ContextId::parse("ctx-fork-setup-race-dst").unwrap();
    let fork_task = {
        let sm = Arc::clone(&sm);
        let src = reconcile_src_ctx.clone();
        let dst = fork_setup_dst.clone();
        let agent = agent.clone();
        let obs = new_obs();
        tokio::spawn(async move {
            sm.checkout_fork_turn_pinned_observed(
                &src,
                &dst,
                agent,
                None,
                None,
                obs,
                Some(&setup_pin),
            )
            .await
        })
    };
    cfg_entered.notified().await;
    // Reconcile the source in-place from "m-reconciled" to "m-during-setup" and finish its turn.
    let t_mid = sm
        .checkout_turn(
            &reconcile_src_ctx,
            agent.clone(),
            Some(bridge_core::domain::AgentOverride {
                model: Some("m-during-setup".into()),
                effort: None,
                mode: None,
            }),
            None,
        )
        .await
        .unwrap();
    sm.finish_turn(&reconcile_src_ctx, t_mid.generation, &t_mid.op)
        .await;
    cfg_release.notify_one();
    let mid_res = fork_task.await.unwrap();
    assert!(
        matches!(
            mid_res,
            Err(BridgeError::ForkRefused {
                reason: ForkRefusal::SourceExpired
            })
        ),
        "in-place source reconcile during target configure_session must refuse SourceExpired, got {:?}",
        mid_res.err()
    );
    assert_eq!(
        forks.load(Ordering::SeqCst),
        0,
        "reconcile during target configure_session must prevent fork_session"
    );

    // 7. A replacing reload retiring the source lease WHILE target `configure_session` is paused
    //    must ALSO refuse `SourceExpired` before `fork_session` is called.
    let reload_pin = sm
        .fork_selection(&reconcile_src_ctx, None)
        .await
        .unwrap()
        .expect("fork selection before replacing reload during setup");
    let reload_entered = Arc::new(tokio::sync::Notify::new());
    let reload_release = Arc::new(tokio::sync::Notify::new());
    *configure_gate.lock().unwrap() =
        Some((Arc::clone(&reload_entered), Arc::clone(&reload_release)));
    let fork_reload_dst = ContextId::parse("ctx-fork-reload-setup-dst").unwrap();
    let fork_reload_task = {
        let sm = Arc::clone(&sm);
        let src = reconcile_src_ctx.clone();
        let dst = fork_reload_dst.clone();
        let obs = new_obs();
        tokio::spawn(async move {
            sm.checkout_fork_turn_pinned_observed(
                &src,
                &dst,
                agent,
                None,
                None,
                obs,
                Some(&reload_pin),
            )
            .await
        })
    };
    reload_entered.notified().await;
    // Replacing reload: auth-b -> auth-c retires the source lease while handle/gen/fingerprint stay identical.
    registry
        .apply(make_snap("auth-c", "acct-c", Some("write")))
        .await
        .unwrap();
    reload_release.notify_one();
    let reload_res = fork_reload_task.await.unwrap();
    assert!(
        matches!(
            reload_res,
            Err(BridgeError::ForkRefused {
                reason: ForkRefusal::SourceExpired
            })
        ),
        "replacing reload during target configure_session must refuse SourceExpired, got {:?}",
        reload_res.err()
    );
    assert_eq!(
        forks.load(Ordering::SeqCst),
        0,
        "replacing reload during target configure_session must prevent fork_session"
    );
    assert!(prompts.lock().unwrap().is_empty());
    let _ = AccountingV1::new(Arc::new(
        bridge_store::sqlite::SqliteStore::open_in_memory().unwrap(),
    ));
}

#[tokio::test]
async fn missing_agent_added_and_replaced_during_accounting_never_skews_cold_or_fanout() {
    use bridge_core::accounting::{AccountingV1, BillingIdentityProviderV1};
    use bridge_core::domain::{AgentEntry, AgentKind, Part, RegistrySnapshot};
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendResourceFlightV1, BackendStream, Update,
    };
    use bridge_core::routing::{BillingIdentityV1, BillingModeV1};
    use bridge_core::task_store::{
        ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus,
    };
    use bridge_registry::registry::Registry;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use std::time::Duration;

    struct GenBackend {
        tag: &'static str,
        prompts: Arc<Mutex<Vec<&'static str>>>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for GenBackend {
        async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
            self.prompts.lock().unwrap().push(self.tag);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(Update::Text(format!("from-{}", self.tag))),
                Ok(Update::done("end_turn")),
            ])))
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct RegistryBilling(Arc<Registry>);
    impl BillingIdentityProviderV1 for RegistryBilling {
        fn identity(
            &self,
            agent: &str,
            model: Option<&str>,
        ) -> Option<bridge_core::accounting::BillingIdentityV1> {
            self.0
                .billing_snapshot()
                .and_then(|s| s.identity(agent, model))
        }
        fn accepts_registry_snapshot(&self) -> bool {
            true
        }
    }

    struct AddAndReplaceDuringAccountingStore {
        inner: Arc<bridge_store::sqlite::SqliteStore>,
        registry: Arc<Registry>,
        gen_a: RegistrySnapshot,
        gen_b: RegistrySnapshot,
        armed: AtomicBool,
    }
    #[async_trait::async_trait]
    impl bridge_core::harvest::HarvestAuditStore for AddAndReplaceDuringAccountingStore {
        async fn commit_bundle(
            &self,
            _: bridge_core::harvest::HarvestRawRecordV1,
            _: bridge_core::harvest::HarvestSanitizationDecisionV1,
        ) -> Result<
            bridge_core::harvest::HarvestAuditCommit,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
        async fn get_by_audit_id(
            &self,
            _: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
        async fn get_by_attempt_key(
            &self,
            _: &str,
            _: &str,
            _: u32,
            _: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
        async fn list_by_task_id(
            &self,
            _: &str,
            _: Option<&str>,
            _: u32,
        ) -> Result<
            Vec<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
    }
    #[async_trait::async_trait]
    impl TaskStore for AddAndReplaceDuringAccountingStore {
        async fn start_usage_attempt_v1(&self, row: &UsageAttemptV1) -> Result<(), BridgeError> {
            self.inner.start_usage_attempt_v1(row).await?;
            if self.armed.swap(false, Ordering::SeqCst) {
                // Simulate reload inserting agent as gen-A then replacing with gen-B while the
                // accounting row is written.
                self.registry.apply(self.gen_a.clone()).await.unwrap();
                self.registry.apply(self.gen_b.clone()).await.unwrap();
            }
            Ok(())
        }
        async fn update_usage_attempt_v1(
            &self,
            id: &str,
            d: bool,
            u: Option<bridge_core::orch::UsageSnapshot>,
            f: bool,
        ) -> Result<(), BridgeError> {
            self.inner.update_usage_attempt_v1(id, d, u, f).await
        }
        async fn update_usage_attempt_with_resolved_model_v1(
            &self,
            id: &str,
            d: bool,
            u: Option<bridge_core::orch::UsageSnapshot>,
            f: bool,
            m: Option<&str>,
        ) -> Result<(), BridgeError> {
            self.inner
                .update_usage_attempt_with_resolved_model_v1(id, d, u, f, m)
                .await
        }
        async fn usage_summary_v1(&self, q: &UsageQueryV1) -> Result<UsageSummaryV1, BridgeError> {
            self.inner.usage_summary_v1(q).await
        }
        async fn create(&self, _: &TaskRecord) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn set_terminal(
            &self,
            _: &TaskId,
            _: TaskRecordStatus,
            _: Option<&str>,
            _: Option<&str>,
            _: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn get(&self, _: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn list(&self, _: usize) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn sweep_interrupted(&self, _: i64) -> Result<u64, BridgeError> {
            unreachable!()
        }
        async fn cancel_if_working(&self, _: &TaskId, _: i64) -> Result<bool, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &str,
            _: bool,
            _: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn node_checkpoints(
            &self,
            _: &TaskId,
        ) -> Result<
            Vec<(
                NodeId,
                String,
                bool,
                Option<bridge_core::orch::UsageSnapshot>,
            )>,
            BridgeError,
        > {
            unreachable!()
        }
        async fn claim_resume_attempt(
            &self,
            _: &TaskId,
            _: u32,
            _: i64,
        ) -> Result<ResumeClaim, BridgeError> {
            unreachable!()
        }
        async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn record_node_started(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &OperationId,
            _: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint_sequenced(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &OperationId,
            _: &str,
            _: bool,
            _: i64,
            _: Option<&bridge_core::orch::UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn set_terminal_sequenced(
            &self,
            _: &TaskId,
            _: &OperationId,
            _: TaskRecordStatus,
            _: Option<&str>,
            _: Option<&str>,
            _: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn journal_from(
            &self,
            _: &TaskId,
            _: i64,
        ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
            unreachable!()
        }
        async fn progress_snapshot(&self, _: &TaskId) -> Result<TaskProgressSnapshot, BridgeError> {
            unreachable!()
        }
    }

    let make_entry = |id: &str, auth: &str| AgentEntry {
        id: AgentId::parse(id).unwrap(),
        cmd: Some("bin".into()),
        base_url: None,
        api_key_env: None,
        args: vec![],
        kind: AgentKind::Acp,
        model_provider: None,
        model: Some("model".into()),
        effort: None,
        mode: None,
        preflight: false,
        fallback_models: vec![],
        cwd: None,
        session_cwd: None,
        sandbox: None,
        watchdog: None,
        liveness: None,
        auth_method: Some(auth.into()),
        pre_authenticated: false,
        host_fallback_eligible: false,
        rename_new_sessions: false,
        name: Some(id.to_owned()),
        description: None,
        tags: vec![],
        version: None,
        mcp: vec![],
        mcp_delivery: Default::default(),
        extensions: Default::default(),
    };
    let snap_without_late = RegistrySnapshot {
        default: AgentId::parse("default-agent").unwrap(),
        entries: vec![make_entry("default-agent", "auth-0")],
        allowed_cmds: vec!["bin".into()],
        billing_identities: vec![],
    };
    let snap_with_late = |auth: &str, group: &str| RegistrySnapshot {
        default: AgentId::parse("default-agent").unwrap(),
        entries: vec![
            make_entry("default-agent", "auth-0"),
            make_entry("late", auth),
        ],
        allowed_cmds: vec!["bin".into()],
        billing_identities: vec![BillingIdentityV1 {
            agent: AgentId::parse("late").unwrap(),
            effective_model: "model".into(),
            billing_mode: BillingModeV1::Metered,
            account_group: group.into(),
        }],
    };

    struct StaleDefaultRegistry {
        inner: Arc<Registry>,
        stale_default: AgentId,
    }
    #[async_trait::async_trait]
    impl AgentRegistry for StaleDefaultRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<bridge_core::ports::Resolved, BridgeError> {
            self.inner.resolve(id).await
        }
        async fn resolve_observed(
            &self,
            id: &AgentId,
            observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
        ) -> Result<bridge_core::ports::Resolved, BridgeError> {
            self.inner.resolve_observed(id, observer).await
        }
        fn supports_admitted_resolution(&self) -> bool {
            self.inner.supports_admitted_resolution()
        }
        async fn resolve_admitted_observed(
            &self,
            entry: &Arc<AgentEntry>,
            observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
        ) -> Result<bridge_core::ports::Resolved, BridgeError> {
            self.inner.resolve_admitted_observed(entry, observer).await
        }
        fn bind_entry_use(&self, id: &AgentId) -> Option<bridge_core::ports::BoundEntryUseV1> {
            self.inner.bind_entry_use(id)
        }
        async fn resolve_bound_entry(
            &self,
            bound: &bridge_core::ports::BoundEntryUseV1,
            observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
        ) -> Result<bridge_core::ports::Resolved, BridgeError> {
            self.inner.resolve_bound_entry(bound, observer).await
        }
        fn billing_snapshot_for_lease(
            &self,
            agent: &AgentId,
            lease: &dyn bridge_core::ports::Lease,
        ) -> Result<Option<BillingSnapshotV1>, BridgeError> {
            self.inner.billing_snapshot_for_lease(agent, lease)
        }
        fn entry_and_billing_for_lease(
            &self,
            agent: &AgentId,
            lease: &dyn bridge_core::ports::Lease,
        ) -> Result<(Option<Arc<AgentEntry>>, Option<BillingSnapshotV1>), BridgeError> {
            self.inner.entry_and_billing_for_lease(agent, lease)
        }
        fn billing_snapshot(&self) -> Option<BillingSnapshotV1> {
            self.inner.billing_snapshot()
        }
        fn default_id(&self) -> AgentId {
            self.stale_default.clone()
        }
        fn configured_effective(
            &self,
            id: &AgentId,
        ) -> Option<bridge_core::domain::EffectiveConfig> {
            self.inner.configured_effective(id)
        }
        fn entry_snapshot(&self, id: &AgentId) -> Option<Arc<AgentEntry>> {
            self.inner.entry_snapshot(id)
        }
        async fn invalidate(&self, id: &AgentId) {
            self.inner.invalidate(id).await;
        }
        async fn invalidate_bound_entry(&self, bound: &bridge_core::ports::BoundEntryUseV1) {
            self.inner.invalidate_bound_entry(bound).await;
        }
        async fn apply(&self, snap: RegistrySnapshot) -> Result<(), BridgeError> {
            self.inner.apply(snap).await
        }
        fn list(&self) -> Vec<AgentId> {
            self.inner.list()
        }
    }

    for fanout in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tasks.sqlite");
        let sqlite =
            Arc::new(bridge_store::sqlite::SqliteStore::open_shared_history(&db_path).unwrap());
        let prompts = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let spawn: bridge_registry::registry::ObservedSpawnFn = {
            let prompts = Arc::clone(&prompts);
            Arc::new(move |entry, _| {
                let tag: &'static str = match entry.auth_method.as_deref() {
                    Some("auth-a") => "gen-a",
                    Some("auth-b") => "gen-b",
                    _ => "other",
                };
                let prompts = Arc::clone(&prompts);
                Box::pin(async move {
                    Ok(Arc::new(GenBackend { tag, prompts }) as Arc<dyn AgentBackend>)
                })
            })
        };
        let registry = Arc::new(Registry::new_observed(snap_without_late.clone(), spawn).unwrap());
        let store = Arc::new(AddAndReplaceDuringAccountingStore {
            inner: Arc::clone(&sqlite),
            registry: Arc::clone(&registry),
            gen_a: snap_with_late("auth-a", "acct-a"),
            gen_b: snap_with_late("auth-b", "acct-b"),
            armed: AtomicBool::new(true),
        });
        let mut accounting = AccountingV1::new(store);
        accounting.billing = Some(Arc::new(RegistryBilling(Arc::clone(&registry))));
        let reg_trait: Arc<dyn AgentRegistry> = if fanout {
            Arc::new(StaleDefaultRegistry {
                inner: Arc::clone(&registry),
                stale_default: AgentId::parse("late").unwrap(),
            })
        } else {
            registry.clone()
        };
        let sm = Arc::new(bridge_coordinator::session_manager::SessionManager::new(
            Arc::clone(&reg_trait),
            Duration::from_secs(3600),
        ));
        let coord = Arc::new(
            bridge_coordinator::Coordinator::new(
                sm,
                None,
                Arc::new(std::collections::HashMap::new()),
                sqlite.clone(),
                sqlite.clone(),
                Arc::new(bridge_policy::permission::AutoPolicy),
                reg_trait,
                Arc::new(bridge_coordinator::clock::SystemClock),
                None,
                Some(bridge_coordinator::batch::BatchRuntime::new_noop(1, 1)),
                Arc::new(bridge_observ::NoopObserver),
                3,
            )
            .with_workflow_history(Ok(sqlite))
            .with_accounting(accounting),
        );
        struct RouteLate(bool);
        impl RouteDecision for RouteLate {
            fn route_before_default(
                &self,
                meta: &TaskMeta,
            ) -> Result<Option<RouteTarget>, BridgeError> {
                self.route(meta).map(Some)
            }
            fn route(&self, _: &TaskMeta) -> Result<RouteTarget, BridgeError> {
                Ok(if self.0 {
                    RouteTarget::Fanout
                } else {
                    RouteTarget::Local(AgentId::parse("late")?)
                })
            }
        }
        let server = Arc::new(bridge_a2a_inbound::server::InboundServer::from_coordinator(
            coord,
            Arc::new(RouteLate(fanout)),
            Arc::new(bridge_policy::auth::AlwaysGrant),
            "http://localhost",
            Arc::new(bridge_a2a_outbound::StubDelegation),
            "late",
        ));
        let owner = AttemptIdentity::initial().unwrap();
        let body = request(server.router(), "SendMessage", &owner, None).await;
        if !fanout {
            assert!(
                body.contains("\"error\""),
                "missing-agent cold dispatch must refuse instead of skewing: {body}"
            );
        } else {
            assert!(
                !body.contains("from-gen-a") && !body.contains("from-gen-b"),
                "missing-agent fanout must not execute gen-a or gen-b: {body}"
            );
        }
        assert!(
            prompts.lock().unwrap().is_empty(),
            "missing-agent dispatch must execute zero prompts (fanout={fanout})"
        );
        let conn =
            rusqlite::Connection::open(db_path.with_extension("sqlite.usage-v1.sqlite")).unwrap();
        let mut stmt = conn
            .prepare("SELECT record_json FROM usage_attempts_v1")
            .unwrap();
        let rows: Vec<UsageAttemptV1> = stmt
            .query_map([], |r| {
                let s: String = r.get(0)?;
                Ok(serde_json::from_str(&s).unwrap())
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "expected 1 undispatched row (fanout={fanout})"
        );
        assert!(
            !rows[0].dispatched,
            "row must remain undispatched (fanout={fanout})"
        );
        assert!(
            rows[0].attribution.billing.is_none(),
            "missing-agent row must not capture post-reload gen-a billing (fanout={fanout})"
        );
    }
}

#[tokio::test]
async fn absent_fork_source_created_during_accounting_refuses_with_zero_forks() {
    use bridge_core::accounting::AccountingV1;
    use bridge_core::domain::{AgentEntry, AgentKind, Part, RegistrySnapshot};
    use bridge_core::error::ForkRefusal;
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendResourceFlightV1, BackendStream, Update,
    };
    use bridge_core::task_store::{
        ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus,
    };
    use bridge_registry::registry::Registry;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Mutex;
    use std::time::Duration;
    use tower::ServiceExt;

    struct CountingForkBackend {
        forks: Arc<AtomicUsize>,
        prompts: Arc<AtomicUsize>,
        stream_entered: Arc<tokio::sync::Notify>,
        stream_release: Arc<tokio::sync::Notify>,
        pause_stream: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for CountingForkBackend {
        async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            if self.pause_stream.swap(false, Ordering::SeqCst) {
                let entered = Arc::clone(&self.stream_entered);
                let release = Arc::clone(&self.stream_release);
                return Ok(Box::pin(futures::stream::unfold(
                    Some((entered, release)),
                    |state| async move {
                        let (entered, release) = state?;
                        entered.notify_one();
                        release.notified().await;
                        Some((Ok(Update::done("end_turn")), None))
                    },
                )));
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(Update::Text("ok".into())),
                Ok(Update::done("end_turn")),
            ])))
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        fn fork_support(&self) -> Result<(), ForkRefusal> {
            Ok(())
        }
        async fn fork_session(&self, _: &SessionId, _: &SessionId) -> Result<(), BridgeError> {
            self.forks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct MintSourceDuringAccountingStore {
        inner: Arc<bridge_store::sqlite::SqliteStore>,
        sm: Mutex<Option<Arc<bridge_coordinator::session_manager::SessionManager>>>,
        mint_ctx: Mutex<Option<String>>,
    }
    #[async_trait::async_trait]
    impl bridge_core::harvest::HarvestAuditStore for MintSourceDuringAccountingStore {
        async fn commit_bundle(
            &self,
            _: bridge_core::harvest::HarvestRawRecordV1,
            _: bridge_core::harvest::HarvestSanitizationDecisionV1,
        ) -> Result<
            bridge_core::harvest::HarvestAuditCommit,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
        async fn get_by_audit_id(
            &self,
            _: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
        async fn get_by_attempt_key(
            &self,
            _: &str,
            _: &str,
            _: u32,
            _: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
        async fn list_by_task_id(
            &self,
            _: &str,
            _: Option<&str>,
            _: u32,
        ) -> Result<
            Vec<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            unreachable!()
        }
    }
    #[async_trait::async_trait]
    impl TaskStore for MintSourceDuringAccountingStore {
        async fn start_usage_attempt_v1(&self, row: &UsageAttemptV1) -> Result<(), BridgeError> {
            self.inner.start_usage_attempt_v1(row).await?;
            let ctx_name = self.mint_ctx.lock().unwrap().take();
            if let Some(ctx_name) = ctx_name {
                let sm = self.sm.lock().unwrap().clone();
                if let Some(sm) = sm {
                    let src = ContextId::parse(ctx_name).unwrap();
                    let t = sm
                        .checkout_turn(&src, AgentId::parse("agent").unwrap(), None, None)
                        .await
                        .unwrap();
                    sm.finish_turn(&src, t.generation, &t.op).await;
                }
            }
            Ok(())
        }
        async fn update_usage_attempt_v1(
            &self,
            id: &str,
            d: bool,
            u: Option<bridge_core::orch::UsageSnapshot>,
            f: bool,
        ) -> Result<(), BridgeError> {
            self.inner.update_usage_attempt_v1(id, d, u, f).await
        }
        async fn update_usage_attempt_with_resolved_model_v1(
            &self,
            id: &str,
            d: bool,
            u: Option<bridge_core::orch::UsageSnapshot>,
            f: bool,
            m: Option<&str>,
        ) -> Result<(), BridgeError> {
            self.inner
                .update_usage_attempt_with_resolved_model_v1(id, d, u, f, m)
                .await
        }
        async fn usage_summary_v1(&self, q: &UsageQueryV1) -> Result<UsageSummaryV1, BridgeError> {
            self.inner.usage_summary_v1(q).await
        }
        async fn create(&self, _: &TaskRecord) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn set_terminal(
            &self,
            _: &TaskId,
            _: TaskRecordStatus,
            _: Option<&str>,
            _: Option<&str>,
            _: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn get(&self, _: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn list(&self, _: usize) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn sweep_interrupted(&self, _: i64) -> Result<u64, BridgeError> {
            unreachable!()
        }
        async fn cancel_if_working(&self, _: &TaskId, _: i64) -> Result<bool, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &str,
            _: bool,
            _: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn node_checkpoints(
            &self,
            _: &TaskId,
        ) -> Result<
            Vec<(
                NodeId,
                String,
                bool,
                Option<bridge_core::orch::UsageSnapshot>,
            )>,
            BridgeError,
        > {
            unreachable!()
        }
        async fn claim_resume_attempt(
            &self,
            _: &TaskId,
            _: u32,
            _: i64,
        ) -> Result<ResumeClaim, BridgeError> {
            unreachable!()
        }
        async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn record_node_started(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &OperationId,
            _: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint_sequenced(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &OperationId,
            _: &str,
            _: bool,
            _: i64,
            _: Option<&bridge_core::orch::UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn set_terminal_sequenced(
            &self,
            _: &TaskId,
            _: &OperationId,
            _: TaskRecordStatus,
            _: Option<&str>,
            _: Option<&str>,
            _: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn journal_from(
            &self,
            _: &TaskId,
            _: i64,
        ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
            unreachable!()
        }
        async fn progress_snapshot(&self, _: &TaskId) -> Result<TaskProgressSnapshot, BridgeError> {
            unreachable!()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("tasks.sqlite");
    let sqlite =
        Arc::new(bridge_store::sqlite::SqliteStore::open_shared_history(&db_path).unwrap());
    let forks = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(AtomicUsize::new(0));
    let stream_entered = Arc::new(tokio::sync::Notify::new());
    let stream_release = Arc::new(tokio::sync::Notify::new());
    let pause_stream = Arc::new(AtomicBool::new(false));
    let agent_id = AgentId::parse("agent").unwrap();
    let entry = AgentEntry {
        id: agent_id.clone(),
        cmd: Some("bin".into()),
        base_url: None,
        api_key_env: None,
        args: vec![],
        kind: AgentKind::Acp,
        model_provider: None,
        model: Some("model-a".into()),
        effort: None,
        mode: None,
        preflight: false,
        fallback_models: vec![],
        cwd: None,
        session_cwd: None,
        sandbox: None,
        watchdog: None,
        liveness: None,
        auth_method: None,
        pre_authenticated: false,
        host_fallback_eligible: false,
        rename_new_sessions: false,
        name: Some("agent".into()),
        description: None,
        tags: vec![],
        version: None,
        mcp: vec![],
        mcp_delivery: Default::default(),
        extensions: Default::default(),
    };
    let snap = RegistrySnapshot {
        default: agent_id,
        entries: vec![entry],
        allowed_cmds: vec!["bin".into()],
        billing_identities: vec![],
    };
    let spawn: bridge_registry::registry::ObservedSpawnFn = {
        let forks = Arc::clone(&forks);
        let prompts = Arc::clone(&prompts);
        let stream_entered = Arc::clone(&stream_entered);
        let stream_release = Arc::clone(&stream_release);
        let pause_stream = Arc::clone(&pause_stream);
        Arc::new(move |_, _| {
            let forks = Arc::clone(&forks);
            let prompts = Arc::clone(&prompts);
            let stream_entered = Arc::clone(&stream_entered);
            let stream_release = Arc::clone(&stream_release);
            let pause_stream = Arc::clone(&pause_stream);
            Box::pin(async move {
                Ok(Arc::new(CountingForkBackend {
                    forks,
                    prompts,
                    stream_entered,
                    stream_release,
                    pause_stream,
                }) as Arc<dyn AgentBackend>)
            })
        })
    };
    let registry: Arc<dyn AgentRegistry> = Arc::new(Registry::new_observed(snap, spawn).unwrap());
    let sm = Arc::new(bridge_coordinator::session_manager::SessionManager::new(
        Arc::clone(&registry),
        Duration::from_secs(3600),
    ));
    let store = Arc::new(MintSourceDuringAccountingStore {
        inner: Arc::clone(&sqlite),
        sm: Mutex::new(Some(Arc::clone(&sm))),
        mint_ctx: Mutex::new(Some("late-fork-src".into())),
    });
    let accounting = AccountingV1::new(Arc::clone(&store) as Arc<dyn TaskStore>);
    let coord = Arc::new(
        bridge_coordinator::Coordinator::new(
            sm,
            None,
            Arc::new(std::collections::HashMap::new()),
            sqlite.clone(),
            sqlite.clone(),
            Arc::new(bridge_policy::permission::AutoPolicy),
            registry,
            Arc::new(bridge_coordinator::clock::SystemClock),
            None,
            Some(bridge_coordinator::batch::BatchRuntime::new_noop(1, 1)),
            Arc::new(bridge_observ::NoopObserver),
            3,
        )
        .with_workflow_history(Ok(sqlite))
        .with_accounting(accounting),
    );
    struct RouteAgent;
    impl RouteDecision for RouteAgent {
        fn route_before_default(
            &self,
            meta: &TaskMeta,
        ) -> Result<Option<RouteTarget>, BridgeError> {
            self.route(meta).map(Some)
        }
        fn route(&self, _: &TaskMeta) -> Result<RouteTarget, BridgeError> {
            Ok(RouteTarget::Local(AgentId::parse("agent")?))
        }
    }
    let server = Arc::new(bridge_a2a_inbound::server::InboundServer::from_coordinator(
        coord,
        Arc::new(RouteAgent),
        Arc::new(bridge_policy::auth::AlwaysGrant),
        "http://localhost",
        Arc::new(bridge_a2a_outbound::StubDelegation),
        "agent",
    ));
    let owner = AttemptIdentity::initial().unwrap();
    let body = serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"SendMessage", "params":{
        "message":{"text":"go", "taskId":owner.execution_id.as_str(), "contextId":"fork-dst-1",
            "metadata":{
                "a2a-bridge.fork_from":"late-fork-src",
                "a2a-bridge.execution_id":owner.execution_id.as_str(),
                "a2a-bridge.attempt_id":owner.attempt_id.as_str()
            }}
    }});
    let response = server
        .clone()
        .router()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/")
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let text = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        text.contains("fork_source_not_found"),
        "absent fork source must settle as fork_source_not_found even if created during accounting: {text}"
    );
    assert_eq!(
        forks.load(Ordering::SeqCst),
        0,
        "must perform zero fork_session calls"
    );
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        0,
        "must perform zero prompts"
    );

    // Also verify when a streaming cold TaskBinding is ALREADY active for the same taskId:
    // `fork_from` must still take precedence over `bound_config` and settle `fork_source_not_found`
    // with zero fork calls even if the absent source appears during accounting.
    let shared_owner = AttemptIdentity::initial().unwrap();
    pause_stream.store(true, Ordering::SeqCst);
    let cold_router = server.clone().router();
    let cold_body = serde_json::json!({"jsonrpc":"2.0", "id":10, "method":"SendStreamingMessage", "params":{
        "message":{"text":"hold-cold", "taskId":shared_owner.execution_id.as_str(),
            "metadata":{
                "a2a-bridge.execution_id":shared_owner.execution_id.as_str(),
                "a2a-bridge.attempt_id":shared_owner.attempt_id.as_str()
            }}
    }});
    let cold_task = tokio::spawn(async move {
        let resp = cold_router
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .header("A2A-Version", "1.0")
                    .body(axum::body::Body::from(cold_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let _ = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
    });
    stream_entered.notified().await;
    // Cold binding is now active for `shared_owner.execution_id`. Arm minting of `late-fork-src-2`
    // during the fork request's accounting write.
    *store.mint_ctx.lock().unwrap() = Some("late-fork-src-2".into());
    let fork_owner = shared_owner.resume().unwrap();
    let fork_body = serde_json::json!({"jsonrpc":"2.0", "id":11, "method":"SendStreamingMessage", "params":{
        "message":{"text":"fork-over-cold", "taskId":shared_owner.execution_id.as_str(), "contextId":"fork-dst-2",
            "metadata":{
                "a2a-bridge.fork_from":"late-fork-src-2",
                "a2a-bridge.execution_id":fork_owner.execution_id.as_str(),
                "a2a-bridge.attempt_id":fork_owner.attempt_id.as_str()
            }}
    }});
    let fork_resp = server
        .router()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/")
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(axum::body::Body::from(fork_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let fork_text = String::from_utf8(
        axum::body::to_bytes(fork_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    stream_release.notify_one();
    cold_task.await.unwrap();
    assert!(
        fork_text.contains("fork_source_not_found"),
        "fork sharing an active cold taskId must still refuse fork_source_not_found: {fork_text}"
    );
    assert_eq!(
        forks.load(Ordering::SeqCst),
        0,
        "must perform zero fork_session calls even with active cold binding"
    );
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        1,
        "only the holding cold turn may prompt; the refused fork must never prompt"
    );
}
