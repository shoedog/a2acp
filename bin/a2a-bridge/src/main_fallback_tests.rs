use super::*;

#[cfg(test)]
use local_fallback_fixture::direct as fallback_billing_fixture;
#[cfg(test)]
#[tokio::test]
async fn production_billing_per_visited_candidate() {
    use bridge_core::{ids::AttemptIdentity, routing::BillingModeV1, task_store::TaskStore};
    for (surface, target, mapped) in [
        ("FanoutSse", "success", true),
        ("Fanout", "success", true),
        ("Fanout", "setup", true),
        ("Fanout", "success", false),
        ("SendMessage", "success", true),
        ("SendStreamingMessage", "success", true),
        ("Mcp", "success", true),
        ("SendMessage", "setup", true),
        ("SendMessage", "success", false),
    ] {
        let identities: Vec<_> = ["source", "target"]
            .into_iter()
            .filter(|name| mapped || *name == "source")
            .map(|name| bridge_core::routing::BillingIdentityV1 {
                agent: bridge_core::ids::AgentId::parse(name).unwrap(),
                effective_model: "shared".into(),
                account_group: name.into(),
                billing_mode: if name == "source" {
                    BillingModeV1::Metered
                } else {
                    BillingModeV1::Subscription
                },
            })
            .collect();
        let billing = Arc::new(config::BillingProviderV1::new(identities.clone()));
        let mut f = fallback_billing_fixture::Fixture::with_billing(
            "shared-reject",
            target,
            false,
            false,
            false,
            billing.clone(),
        );
        let agents = ["source", "target", "last"]
            .map(|id| {
                format!(
                    "[[agents]]\nid={id:?}\ncmd=\"test-cmd\"\nmodel=\"shared\"\ncwd={:?}\n",
                    f.dir.path().join("scope").to_str().unwrap()
                )
            })
            .join("");
        let cfg = RegistryConfig::parse(&format!("default=\"source\"\n{agents}[registry]\nallowed_cmds=[\"test-cmd\"]\n[[routing.chains]]\nid=\"capacity\"\nsource={{agent=\"source\",model=\"shared\"}}\ncauses=[\"quota_exhausted\"]\nsteps=[{{agent=\"target\",model=\"shared\"}},{{agent=\"last\",model=\"shared\"}}]\n[server]\n")).unwrap();
        let registry = f.coordinator.registry();
        let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
            registry.clone(),
            Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
            bridge_core::SessionCwd::parse(f.dir.path().to_str().unwrap()).unwrap(),
            None,
        ));
        f.coordinator = build_coordinator(
            &cfg,
            None,
            billing.clone(),
            f.coordinator.session_manager.clone(),
            Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
                registry.clone(),
            )),
            Default::default(),
            f.store.clone(),
            f.store.clone(),
            f.coordinator.policy(),
            registry,
            Arc::new(bridge_coordinator::clock::SystemClock),
            None,
            None,
            Arc::new(bridge_observ::NoopObserver),
            3,
            false,
            512,
            Ok(f.store.clone()),
            admission,
            PermissionRegistry::new(),
            60,
        )
        .unwrap();
        let owner = AttemptIdentity::initial().unwrap();
        let call = async {
            if surface.starts_with("Fanout") {
                fallback_billing_fixture::Fixture::served_on(
                    f.served_server(true, Arc::new(bridge_a2a_outbound::StubDelegation))
                        .router(),
                    if surface == "FanoutSse" {
                        "SendStreamingMessage"
                    } else {
                        "SendMessage"
                    },
                    &owner,
                    None,
                )
                .await
            } else if surface == "Mcp" {
                f.call("run", None).await.to_string()
            } else {
                f.served(surface, &owner, None).await
            }
        };
        tokio::pin!(call);
        let early = tokio::select! {
            biased;
            _ = f.providers[0].cleanup.0.notified() => None,
            body = &mut call => Some(body),
        };
        assert_eq!(f.rows().len(), 1);
        // Reload the source mapping after its attempt start; the persisted identity is frozen.
        let registry = f.coordinator.registry();
        let mut changed = identities;
        changed[0].account_group = "changed".into();
        let mut snapshot = f.snapshot();
        snapshot.billing_identities = changed;
        billing.apply(registry.as_ref(), snapshot).await.unwrap();
        f.providers[0].cleanup.1.notify_one();
        let body = match early {
            Some(body) => body,
            None => call.await,
        };
        assert_eq!(body.contains("answer"), target == "success", "{body}");
        let rows = f.rows();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        for row in &rows {
            if surface == "SendStreamingMessage" || surface == "FanoutSse" {
                assert_eq!(
                    row.attribution.run_attempt.as_deref(),
                    Some(owner.attempt_id.as_str())
                );
                assert_eq!(
                    row.attribution.execution.as_deref(),
                    Some(owner.execution_id.as_str())
                );
            }
            assert_eq!(row.attribution.effective_model.as_deref(), Some("shared"));
            let name = row.attribution.agent.as_str();
            assert_eq!(row.dispatched, name == "source" || target == "success");
            assert_eq!(
                row.attribution
                    .billing
                    .as_ref()
                    .map(|b| b.account_group.as_str()),
                (name == "source" || mapped).then_some(name)
            );
            if name == "target" && mapped {
                assert_eq!(
                    row.attribution.billing.as_ref().unwrap().billing_mode,
                    "subscription"
                );
            }
        }
        let reopened = bridge_store::sqlite::SqliteStore::open_history_read_only(
            &f.dir.path().join("tasks.sqlite"),
        )
        .unwrap();
        let summary = reopened
            .usage_summary_v1(&Default::default())
            .await
            .unwrap();
        assert_eq!(
            summary
                .buckets
                .iter()
                .map(|b| b.total_tokens.reported_sum)
                .sum::<u64>(),
            if target == "success" { 15 } else { 0 }
        );
        assert_eq!(
            f.providers[2]
                .setup
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}

#[cfg(test)]
#[path = "../tests/fallback_workflow.rs"]
mod local_fallback_fixture;
#[cfg(test)]
#[tokio::test]
async fn workflow_declared_fallback_local_and_retry_accounting() {
    local_fallback_fixture::local_activation(|args, registry, store| async move {
        run_workflow_with_registry(
            &args,
            Some(LocalWorkflowRegistryOverride {
                registry,
                store,
                history_reservation_error: None,
                cancellation: None,
                events: None,
            }),
        )
        .await
        .map_err(|e| e.to_string())
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn workflow_declared_fallback_served_client_with_envelope_context() {
    local_fallback_fixture::served_cli_activation(|args| async move {
        run_workflow_cmd(&args).await.map_err(|e| e.to_string())
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round4_history_degradation_uses_final_fallback_authority() {
    local_fallback_fixture::round4_history_admission(|args, registry, store, reason| async move {
        run_workflow_with_registry(
            &args,
            Some(LocalWorkflowRegistryOverride {
                registry,
                store,
                history_reservation_error: Some(reason),
                cancellation: None,
                events: None,
            }),
        )
        .await
        .map_err(|error| error.to_string())
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round5_persisted_attempt_telemetry_parity() {
    local_fallback_fixture::round5_persisted_attempt_telemetry_parity(
        |args, registry, store| async move {
            run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: None,
                    events: None,
                }),
            )
            .await
            .map_err(|error| error.to_string())
        },
    )
    .await;
}

#[cfg(test)]
async fn round6_run_harvest_publication(audit_failure: bool) {
    local_fallback_fixture::round6_harvest_publication(
        |args, registry, store| async move {
            run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: None,
                    events: None,
                }),
            )
            .await
            .map_err(|error| error.to_string())
        },
        audit_failure,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round6_harvested_body_matches_cli_checkpoint_and_replay() {
    round6_run_harvest_publication(false).await;
}

#[cfg(test)]
#[tokio::test]
async fn round6_audit_failure_leaves_no_successful_checkpoint() {
    round6_run_harvest_publication(true).await;
}

#[cfg(test)]
async fn round7_run_terminal_publication(behavior: &'static str, chain: bool) {
    local_fallback_fixture::round7_terminal_publication(
        |args, registry, store| async move {
            run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: None,
                    events: None,
                }),
            )
            .await
            .map_err(|error| error.to_string())
        },
        behavior,
        chain,
        local_fallback_fixture::TerminalPublicationShape::Single,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn single_missing_v1_preserves_node_success() {
    round8_run_terminal_publication(
        "v1-missing",
        local_fallback_fixture::TerminalPublicationShape::Single,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round7_v1_valid_evidence_publication_matches_cli() {
    round7_run_terminal_publication("v1-final", true).await;
}

#[cfg(test)]
#[tokio::test]
async fn round7_legacy_publication_matches_cli() {
    round7_run_terminal_publication("final-only", true).await;
}

#[cfg(test)]
#[tokio::test]
async fn round7_v1_missing_evidence_without_chain_is_unchanged() {
    round7_run_terminal_publication("v1-missing", false).await;
}

#[cfg(test)]
async fn round8_run_terminal_publication(
    behavior: &'static str,
    shape: local_fallback_fixture::TerminalPublicationShape,
) {
    let mut projections = Vec::new();
    for chain in [false, true] {
        projections.push(
            local_fallback_fixture::round7_terminal_publication(
                |args, registry, store| async move {
                    let events = LocalWorkflowEvents::default();
                    let result = run_workflow_with_registry(
                        &args,
                        Some(LocalWorkflowRegistryOverride {
                            registry,
                            store,
                            history_reservation_error: None,
                            cancellation: None,
                            events: Some(events.clone()),
                        }),
                    )
                    .await
                    .map_err(|error| error.to_string());
                    assert_local_node_completion(
                        &events,
                        true,
                        behavior.starts_with("v1-").then_some(7),
                    );
                    result
                },
                behavior,
                chain,
                shape,
            )
            .await,
        );
    }
    assert_eq!(projections[0], projections[1], "{behavior}");
}

#[cfg(test)]
#[tokio::test]
async fn two_turn_missing_v1_matches_ordinary() {
    round8_run_terminal_publication(
        "v1-missing",
        local_fallback_fixture::TerminalPublicationShape::Predecessor,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round8_two_node_v1_valid_matches_ordinary() {
    round8_run_terminal_publication(
        "v1-final",
        local_fallback_fixture::TerminalPublicationShape::Predecessor,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round8_two_node_legacy_matches_ordinary() {
    round8_run_terminal_publication(
        "final-only",
        local_fallback_fixture::TerminalPublicationShape::Predecessor,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn round8_candidate_before_later_turn_matches_ordinary() {
    round8_run_terminal_publication(
        "v1-missing",
        local_fallback_fixture::TerminalPublicationShape::Successor,
    )
    .await;
}

#[cfg(test)]
async fn run_seam_publication_exit(case: &'static str) {
    local_fallback_fixture::seam_publication_exits(
        |args, registry, store, cancellation| async move {
            let events = LocalWorkflowEvents::default();
            let result = run_workflow_with_registry(
                &args,
                Some(LocalWorkflowRegistryOverride {
                    registry,
                    store,
                    history_reservation_error: None,
                    cancellation: Some(cancellation),
                    events: Some(events.clone()),
                }),
            )
            .await
            .map_err(|error| error.to_string());
            assert_local_node_completion(
                &events,
                !matches!(case, "own-audit" | "own-transaction"),
                Some(7),
            );
            if matches!(case, "audit" | "own-audit") {
                assert!(events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, Err(BridgeError::HarvestAuditPersistFailed { .. }))));
            } else if case == "own-transaction" {
                assert!(events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, Err(BridgeError::StoreFailure))));
            }
            result
        },
        case,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn later_setup_failure_preserves_completed_candidate() {
    run_seam_publication_exit("setup").await;
}
#[cfg(test)]
#[tokio::test]
async fn later_executor_error_preserves_completed_candidate() {
    run_seam_publication_exit("audit").await;
}
#[cfg(test)]
#[tokio::test]
async fn later_cancellation_preserves_completed_candidate() {
    run_seam_publication_exit("cancel-before").await;
    run_seam_publication_exit("cancel-running").await;
}
#[cfg(test)]
#[tokio::test]
async fn dependent_observes_committed_candidate() {
    run_seam_publication_exit("observe").await;
}
#[cfg(test)]
#[tokio::test]
async fn own_publication_failure_blocks_dependents() {
    run_seam_publication_exit("own-audit").await;
    run_seam_publication_exit("own-transaction").await;
}

#[cfg(test)]
fn assert_local_node_completion(events: &LocalWorkflowEvents, published: bool, used: Option<u64>) {
    let events = events.lock().unwrap();
    let completions: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Ok(bridge_workflow::executor::WorkflowEvent::NodeFinished {
                node,
                ok: true,
                output,
                usage,
                ..
            }) if node.as_str() == "node" => Some((output, usage)),
            _ => None,
        })
        .collect();
    assert_eq!(completions.len(), usize::from(published));
    if published {
        assert_eq!(completions[0].0, "answer");
        assert_eq!(completions[0].1.as_ref().and_then(|usage| usage.used), used);
    }
}
