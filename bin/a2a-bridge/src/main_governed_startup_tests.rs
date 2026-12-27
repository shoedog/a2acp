use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_installation_precedes_reaper_registration() {
    for caps in [
        "",
        "[[governance.rules]]\nid='request'\nselector='each_request'\nlimits={turns=1}\n",
    ] {
        REAPER_START_POLICIES.with(|policies| policies.borrow_mut().clear());
        let startup = governance_config::served_startup(&format!(
            "default='a'\n[[agents]]\nid='a'\ncmd='never-spawn'\n[server]\n{caps}"
        ))
        .unwrap();
        let spawn: SpawnFn =
            Arc::new(|_| Box::pin(async { panic!("startup must not spawn an adapter") }));
        let registry: Arc<dyn AgentRegistry> =
            Arc::new(Registry::new(startup.snapshot, spawn).unwrap());
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let clock: Arc<dyn bridge_coordinator::clock::Clock> =
            Arc::new(bridge_coordinator::clock::SystemClock);
        let manager = Arc::new(
            bridge_coordinator::session_manager::SessionManager::new_with_clock(
                registry.clone(),
                Duration::from_secs(1),
                clock.clone(),
            ),
        );
        let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
            registry.clone(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
            registry.clone(),
            Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
            bridge_core::SessionCwd::parse(dir.path().to_str().unwrap()).unwrap(),
            None,
        ));
        let coordinator = build_coordinator(
            &startup.config,
            startup.policy,
            startup.config.billing_provider_v1().unwrap(),
            manager,
            executor,
            Default::default(),
            store.clone(),
            store.clone(),
            make_policy(&startup.config.server),
            registry,
            clock,
            None,
            None,
            Arc::new(bridge_observ::NoopObserver),
            3,
            false,
            512,
            Ok(store),
            admission,
            PermissionRegistry::new(),
            1,
        )
        .unwrap();
        // This synchronous witness is recorded at the production spawn seam, before the
        // initial reaper tick can race any session-table access on the second worker.
        REAPER_START_POLICIES
            .with(|policies| assert_eq!(*policies.borrow(), vec![!caps.is_empty()]));
        tokio::task::yield_now().await;
        assert_eq!(coordinator.has_budget_policy(), !caps.is_empty());
        assert!(!coordinator.session_manager.has_live_contexts().await);
    }
}
