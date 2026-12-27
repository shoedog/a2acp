use super::*;
use bridge_core::{accounting::AccountingV1, harvest::*, ids::*, task_store::*};

// Admit a real single-use preparation, then fail only its settlement write.
struct RejectSettlement;
#[async_trait::async_trait]
impl HarvestAuditStore for RejectSettlement {
    async fn commit_bundle(
        &self,
        _: HarvestRawRecordV1,
        _: HarvestSanitizationDecisionV1,
    ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
        unreachable!()
    }
    async fn get_by_audit_id(
        &self,
        _: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        unreachable!()
    }
    async fn get_by_attempt_key(
        &self,
        _: &str,
        _: &str,
        _: u32,
        _: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        unreachable!()
    }
    async fn list_by_task_id(
        &self,
        _: &str,
        _: Option<&str>,
        _: u32,
    ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        unreachable!()
    }
}
#[async_trait::async_trait]
impl TaskStore for RejectSettlement {
    async fn start_usage_attempt_v1(&self, _: &UsageAttemptV1) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn update_usage_attempt_v1(
        &self,
        _: &str,
        _: bool,
        _: Option<UsageSnapshot>,
        _: bool,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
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
    ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError> {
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
        _: Option<&UsageSnapshot>,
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
    async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
        unreachable!()
    }
}

#[tokio::test]
async fn settlement_preserves_original_class_and_grants_no_replay() {
    let invocation = WorkflowAccountingInvocationV1::new(
        AccountingV1::new(Arc::new(RejectSettlement)),
        AttemptIdentity::initial().unwrap(),
        WorkflowId::parse("settlement").unwrap(),
    );
    let prepared = invocation
        .select(
            &NodeId::parse("node").unwrap(),
            &AgentId::parse("agent").unwrap(),
            "preflight",
            &Default::default(),
        )
        .unwrap()
        .prepare()
        .await
        .unwrap();
    let original = BridgeError::ConfigMismatch {
        field: "provider_selection",
    };
    let failure = settle_accounting_preparation(&mut Some(prepared), original.clone())
        .await
        .unwrap_err();
    assert_eq!(failure.original, original);
    assert_eq!(classify_failure(&failure.original), FailureClass::Config);
    assert_eq!(failure.persistence, Some(BridgeError::StoreFailure));
    assert_eq!(
        failure.replay,
        bridge_core::routing::ReplayEvidenceV1::default()
    );
    assert_eq!(failure.cleanup, BackendCleanupDispositionV1::Unknown);
    assert!(PreflightFailure::Accounting(failure).retain_in_run_cache());
}
