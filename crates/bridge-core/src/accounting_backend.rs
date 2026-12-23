//! The sole prompt-usage capture and budget admission boundary.
use crate::{
    accounting::PreparedUsageAttemptV1, attestation::*, domain::*, error::BridgeError,
    governance::BudgetAdmissionOutcomeV1, ids::*, ports::*,
};
use futures::{Future, StreamExt};
use std::sync::Arc;

pub struct AccountingBackendV1 {
    inner: Arc<dyn AgentBackend>,
}
impl AccountingBackendV1 {
    pub fn new(inner: Arc<dyn AgentBackend>) -> Self {
        Self { inner }
    }
}
impl AccountingBackendV1 {
    // The shared provider-poll decorator is the authority. Preflight storage before
    // polling, then persist dispatch only if that decorator actually reached the provider.
    async fn prompt_polled(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        mut attempt: PreparedUsageAttemptV1,
        observers: Option<BackendObservers>,
        observed: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<BackendStream, crate::translator::AccountingFailureV1> {
        use crate::translator::AccountingFailureV1;
        if attempt.is_admitted() || attempt.has_prompt_gate() {
            return Err(BridgeError::InvalidStateTransition.into());
        }
        match attempt.admit().await? {
            BudgetAdmissionOutcomeV1::Ungoverned => {}
            BudgetAdmissionOutcomeV1::Refused(mut refusal) => {
                refusal.persistence = attempt.preparation_failed().await.err().map(Box::new);
                return Err(AccountingFailureV1::from(BridgeError::BudgetRefused {
                    refusal: Box::new(refusal),
                }));
            }
            _ => return Err(BridgeError::InvalidStateTransition.into()),
        }
        attempt.update(false, None, false).await?;
        let mut prompt = Box::pin(async {
            match observers {
                Some(observers) => {
                    self.inner
                        .prompt_with_observers(session, parts, observers)
                        .await
                }
                None => self.inner.prompt(session, parts).await,
            }
        });
        let first =
            futures::future::poll_fn(|cx| std::task::Poll::Ready(prompt.as_mut().poll(cx))).await;
        if observed.load(std::sync::atomic::Ordering::Acquire) {
            if let Err(error) = attempt.update(true, None, false).await {
                let mut failure = match first {
                    std::task::Poll::Ready(Err(original)) => {
                        AccountingFailureV1::prompt_open_failure(original)
                    }
                    _ => AccountingFailureV1::from(error.clone()),
                };
                failure.persistence = Some(error);
                return Err(failure);
            }
        }
        let result = match first {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => prompt.await,
        };
        let disconnect = attempt.take_disconnect_signal();
        match result {
            Ok(stream) => {
                let resolved_raw_model = self
                    .inner
                    .session_catalog(session)
                    .and_then(|caps| caps.current_model)
                    .and_then(|raw| {
                        crate::accounting::sanitize_resolved_raw_model(&raw).map(str::to_owned)
                    });
                if let Some(model) = resolved_raw_model.as_deref() {
                    if let Err(error) = attempt
                        .update_with_resolved_model(false, None, false, Some(model))
                        .await
                    {
                        let mut failure = AccountingFailureV1::from(error.clone());
                        failure.persistence = Some(error);
                        return Err(failure);
                    }
                }
                Ok(capture(stream, attempt, disconnect, resolved_raw_model))
            }
            Err(error) => {
                let mut failure = AccountingFailureV1::prompt_open_failure(error);
                if !observed.load(std::sync::atomic::Ordering::Acquire) {
                    failure.persistence = attempt.preparation_failed().await.err();
                }
                Err(failure)
            }
        }
    }

    pub async fn prompt_prepared_v1(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        mut attempt: PreparedUsageAttemptV1,
        observers: Option<BackendObservers>,
    ) -> Result<BackendStream, crate::translator::AccountingFailureV1> {
        if let Some(observed) = attempt.provider_poll.take() {
            return self
                .prompt_polled(session, parts, attempt, observers, observed)
                .await;
        }
        let gate = attempt.take_prompt_gate();
        let settlement = attempt.preparation_settlement();
        let mut prompt = Box::pin(self.prompt_accounted_v1(session, parts, attempt, observers));
        let result = match gate {
            Some(gate) => match gate.first_poll(session, &self.inner, &mut prompt).await {
                Ok(std::task::Poll::Ready(result)) => result,
                Ok(std::task::Poll::Pending) => prompt.await,
                Err(mut failure) => {
                    drop(prompt); // the provider has never been polled
                    failure.replay.prompt_acceptance =
                        crate::routing::ExclusionEvidenceV1::Excluded;
                    failure.replay.effects = crate::routing::ExclusionEvidenceV1::Excluded;
                    failure.persistence = settlement.await.err();
                    return Err(failure);
                }
            },
            None => prompt.await,
        };
        result.map_err(crate::translator::AccountingFailureV1::prompt_open_failure)
    }
}
#[async_trait::async_trait]
impl AgentBackend for AccountingBackendV1 {
    async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    async fn prompt_accounted_v1(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        mut attempt: PreparedUsageAttemptV1,
        observers: Option<BackendObservers>,
    ) -> Result<BackendStream, BridgeError> {
        // Governed prompt gates must travel through the composite-error seam.
        // The legacy backend trait cannot represent a primary plus persistence error.
        if attempt.has_prompt_gate() {
            return Err(BridgeError::InvalidStateTransition);
        }
        let admission = match attempt.take_permit() {
            Some(permit) => BudgetAdmissionOutcomeV1::Admitted(permit),
            None => attempt.admit().await?,
        };
        match admission {
            BudgetAdmissionOutcomeV1::Ungoverned => attempt.update(true, None, false).await?,
            BudgetAdmissionOutcomeV1::Admitted(permit) => {
                // Consuming the single-use permit authorizes exactly this inner prompt.
                // Admission already committed dispatch intent atomically with liability.
                let _reservation = permit.into_reservation();
            }
            BudgetAdmissionOutcomeV1::Refused(mut refusal) => {
                refusal.persistence = attempt.preparation_failed().await.err().map(Box::new);
                return Err(BridgeError::BudgetRefused {
                    refusal: Box::new(refusal),
                });
            }
        }
        let result = match observers {
            Some(observers) => {
                self.inner
                    .prompt_with_observers(session, parts, observers)
                    .await
            }
            None => self.inner.prompt(session, parts).await,
        };
        // Errors can follow acceptance; only Done affirms provider settlement.
        let disconnect = attempt.take_disconnect_signal();
        let stream = result?;
        let resolved_raw_model = self
            .inner
            .session_catalog(session)
            .and_then(|caps| caps.current_model)
            .and_then(|raw| {
                crate::accounting::sanitize_resolved_raw_model(&raw).map(str::to_owned)
            });
        if let Some(model) = resolved_raw_model.as_deref() {
            attempt
                .update_with_resolved_model(false, None, false, Some(model))
                .await?;
        }
        Ok(capture(stream, attempt, disconnect, resolved_raw_model))
    }
    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.inner.cancel(session).await
    }
    async fn cancel_observed(
        &self,
        session: &SessionId,
        observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        self.inner.cancel_observed(session, observer).await
    }
    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        self.inner.resource_flight_v1()
    }
    fn attach_resource_flight_owner_v1(
        &self,
        session: &SessionId,
    ) -> Result<BackendResourceFlightV1, BridgeError> {
        self.inner.attach_resource_flight_owner_v1(session)
    }
    fn transfer_cleanup_deadline_v1(
        &self,
        session: &SessionId,
        reason: crate::resource_flight::BoundedRecoveryReasonV1,
    ) -> Result<crate::retained_resource_flight::CleanupDeadlineTransferV1, BridgeError> {
        self.inner.transfer_cleanup_deadline_v1(session, reason)
    }
    fn prefix_attestation_capability(&self) -> PrefixAttestationCapability {
        self.inner.prefix_attestation_capability()
    }
    fn terminal_evidence_capability(&self) -> crate::terminal_evidence::EvidenceCapability {
        self.inner.terminal_evidence_capability()
    }
    fn bridge_owned_acp_child_liveness(&self) -> crate::terminal_evidence::AcpChildLiveness {
        self.inner.bridge_owned_acp_child_liveness()
    }
    async fn configure_turn(&self, session: &SessionId, meta: crate::permission::TurnMeta) {
        self.inner.configure_turn(session, meta).await
    }
    async fn configure_turn_liveness(
        &self,
        session: &SessionId,
        liveness: crate::turn_liveness::TurnLivenessRequestV1,
    ) {
        self.inner.configure_turn_liveness(session, liveness).await
    }
    async fn configure_session(
        &self,
        session: &SessionId,
        spec: &crate::domain::SessionSpec,
    ) -> Result<(), BridgeError> {
        self.inner.configure_session(session, spec).await
    }
    async fn configure_bound_session(
        &self,
        session: &SessionId,
        spec: &crate::execution_policy::BoundSessionSpecV1,
    ) -> Result<(), BridgeError> {
        self.inner.configure_bound_session(session, spec).await
    }
    fn session_catalog(&self, session: &SessionId) -> Option<crate::catalog::AgentCaps> {
        self.inner.session_catalog(session)
    }
    async fn forget_session(&self, session: &SessionId) {
        self.inner.forget_session(session).await
    }
    async fn forget_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.inner.forget_session_checked(session).await
    }
    async fn forget_session_observed(
        &self,
        session: &SessionId,
        observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.inner.forget_session_observed(session, observer).await
    }
    async fn release_session(&self, session: &SessionId) {
        self.inner.release_session(session).await
    }
    async fn release_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.inner.release_session_checked(session).await
    }
    async fn release_session_observed(
        &self,
        session: &SessionId,
        observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.inner.release_session_observed(session, observer).await
    }
    async fn preserve_checkout_v1(
        &self,
        session: &SessionId,
        reason: CheckoutPreservationReasonV1,
    ) -> CheckoutPreservationV1 {
        self.inner.preserve_checkout_v1(session, reason).await
    }
    async fn settle_workflow_checkout_v1(
        &self,
        session: &SessionId,
        outcome: WorkflowCheckoutOutcomeV1,
    ) -> CheckoutSettlementV1 {
        self.inner
            .settle_workflow_checkout_v1(session, outcome)
            .await
    }
    async fn reconcile_config(
        &self,
        session: &SessionId,
        spec: &crate::domain::SessionSpec,
    ) -> Result<crate::orch::ReconcileOutcome, BridgeError> {
        self.inner.reconcile_config(session, spec).await
    }
    fn capabilities(&self) -> crate::orch::AgentSessionCaps {
        self.inner.capabilities()
    }
    fn fork_support(&self) -> Result<(), crate::error::ForkRefusal> {
        self.inner.fork_support()
    }
    async fn fork_session(
        &self,
        source: &SessionId,
        target: &SessionId,
    ) -> Result<(), BridgeError> {
        self.inner.fork_session(source, target).await
    }
    async fn set_host_custody(&self, held: bool) -> Result<(), BridgeError> {
        self.inner.set_host_custody(held).await
    }
    async fn retire(&self) -> Result<(), BridgeError> {
        self.inner.retire().await
    }
}

fn capture(
    mut stream: BackendStream,
    attempt: PreparedUsageAttemptV1,
    disconnect: Option<crate::translator::DisconnectDrainSignal>,
    resolved_raw_model: Option<String>,
) -> BackendStream {
    if let Some(sig) = &disconnect {
        sig.mark_prompt_opened();
    }
    Box::pin(async_stream::try_stream! {
        loop {
            let item = if let Some(sig) = &disconnect {
                match sig.next_item(&mut stream).await {
                    crate::translator::NextOnDisconnect::Item(item) => item,
                    crate::translator::NextOnDisconnect::Eof => break,
                    crate::translator::NextOnDisconnect::StoppedPending => return,
                }
            } else {
                match stream.next().await {
                    Some(item) => item,
                    None => break,
                }
            };
            match &item {
                Ok(Update::Usage(usage)) => {
                    attempt
                        .update_with_resolved_model(
                            false,
                            Some(usage.clone()),
                            false,
                            resolved_raw_model.as_deref(),
                        )
                        .await?;
                }
                Ok(Update::Done { .. }) => {
                    attempt
                        .update_with_resolved_model(
                            false,
                            None,
                            true,
                            resolved_raw_model.as_deref(),
                        )
                        .await?;
                    yield item?;
                    return;
                }
                _ => {}
            }
            yield item?;
        }
        Err(BridgeError::MissingTerminal)?;
    })
}
