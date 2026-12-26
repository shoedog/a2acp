use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingProvider(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl AgentBackend for CountingProvider {
    async fn prompt(
        &self,
        _: &SessionId,
        _: Vec<Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(BridgeError::ModelNotAvailable)
    }
    async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[tokio::test]
async fn cancellation_during_scope_validation_never_polls_provider() {
    let polls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(std::sync::Barrier::new(2));
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let release = gate.clone();
    let thread = std::thread::spawn(move || {
        release.wait();
        stop.cancel();
        release.wait();
    });
    let observed = Arc::new(AtomicBool::new(false));
    let backend = CandidatePollV1 {
        backend: Arc::new(CountingProvider(polls.clone())),
        observed: observed.clone(),
        cancel,
        first_poll: Arc::new(tokio::sync::Mutex::new(())),
        scope: Arc::new(move || {
            gate.wait();
            gate.wait();
            true
        }),
    };
    let result = backend
        .prompt_with_observers(
            &SessionId::parse("scope-cancel").unwrap(),
            vec![],
            BackendObservers::diagnostic_only(Arc::new(
                bridge_core::diagnostics::NoopDiagnosticObserver::default(),
            )),
        )
        .await;
    thread.join().unwrap();
    assert_eq!(
        polls.load(Ordering::SeqCst),
        0,
        "canceled scope validation dispatched a provider poll"
    );
    assert!(!observed.load(Ordering::SeqCst));
    assert!(matches!(result, Err(BridgeError::SessionExpired)));
}
