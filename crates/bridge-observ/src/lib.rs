//! bridge-observ — tracing and Prometheus exports for operational observability.

use bridge_core::orch::{TerminalUsage, UsageSnapshot};
use bridge_core::ports::{
    FailureClass, ObsEvent, Observer, TurnContext, TurnOutcome, UsageFinalization, WorkflowObsEvent,
};
use bridge_core::task_store::{
    TaskStore, TurnLogFinalized, TurnLogFinished, TurnUsageFinalization,
};
use prometheus::{
    CounterVec, Encoder, HistogramOpts, HistogramVec, IntCounterVec, IntGauge, Opts, Registry,
    TextEncoder,
};
use std::collections::HashSet;
use std::{
    panic,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

/// Fallback no-op implementation, useful where observability is disabled.
pub struct NoopObserver;

impl Observer for NoopObserver {
    fn record(&self, _e: &ObsEvent<'_>) {}
}

/// Observability fanout sink: forward each event to all configured observers.
pub struct FanoutObserver {
    sinks: Vec<Arc<dyn Observer>>,
}

impl FanoutObserver {
    pub fn new(sinks: Vec<Arc<dyn Observer>>) -> Self {
        Self { sinks }
    }
}

impl Observer for FanoutObserver {
    fn record(&self, e: &ObsEvent<'_>) {
        for sink in &self.sinks {
            let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| sink.record(e)));
        }
    }

    fn record_workflow(&self, event: &WorkflowObsEvent<'_>) {
        for sink in &self.sinks {
            let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| sink.record_workflow(event)));
        }
    }
}

/// Emission-time deduplication decorator.
///
/// A turn's final lifecycle event or finalization event is forwarded at most once to the
/// wrapped observer, so sink fanout stays in lock-step for both sink types.
pub struct DedupObserver {
    inner: Arc<dyn Observer>,
    dedupe: Arc<TurnDedupe>,
}

impl DedupObserver {
    pub fn new(inner: Arc<dyn Observer>) -> Self {
        Self {
            inner,
            dedupe: Arc::new(TurnDedupe::default()),
        }
    }

    pub fn new_with_dedupe(inner: Arc<dyn Observer>, dedupe: Arc<TurnDedupe>) -> Self {
        Self { inner, dedupe }
    }
}

impl Observer for DedupObserver {
    fn record(&self, e: &ObsEvent<'_>) {
        match e {
            ObsEvent::TurnFinished { ctx, .. } => {
                if !self.dedupe.mark_finished(&ctx.turn_id) {
                    return;
                }
            }
            ObsEvent::UsageFinalized { ctx, fin, .. } if *fin == UsageFinalization::TurnFinal => {
                if !self.dedupe.mark_usage(&ctx.turn_id) {
                    return;
                }
            }
            ObsEvent::UsageFinalized { .. } => {}
            _ => {}
        }
        self.inner.record(e);
    }

    fn record_workflow(&self, event: &WorkflowObsEvent<'_>) {
        self.inner.record_workflow(event);
    }
}

/// Install a JSON tracing subscriber (env-filter driven). Idempotent-safe: if a
/// global subscriber is already registered this call is a no-op.
pub fn init() {
    use tracing_subscriber::{fmt, EnvFilter};
    let _ = fmt()
        .json()
        .with_env_filter(EnvFilter::from_default_env())
        .try_init();
}

/// [`init`] for the long-running `serve` subcommand: the same JSON-to-stdout subscriber, but filtered by
/// [`serve_env_filter`], so operator-facing warnings appear without configuring `RUST_LOG`. Every other
/// subcommand keeps [`init`] or [`init_stderr`]: they own their stdout. Idempotent-safe.
pub fn init_serve() {
    use tracing_subscriber::{fmt, EnvFilter};
    let rust_log = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    let _ = fmt()
        .json()
        .with_env_filter(serve_env_filter(rust_log.as_deref()))
        .try_init();
}

/// `serve`'s filter for a given `RUST_LOG` value. Parsed exactly like [`init`]'s
/// `EnvFilter::from_default_env` (lossy; empty or only-invalid directives fall back to the default),
/// except that the default level is WARN instead of ERROR. An explicit `RUST_LOG` always wins.
pub fn serve_env_filter(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::{filter::LevelFilter, EnvFilter};
    EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .parse_lossy(rust_log.unwrap_or_default())
}

/// Like [`init`] but writes the JSON trace stream to STDERR, leaving STDOUT clean for protocols that
/// own it (the MCP stdio transport). Idempotent-safe.
pub fn init_stderr() {
    use tracing_subscriber::{fmt, EnvFilter};
    let _ = fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::from_default_env())
        .try_init();
}

/// Build an `info`-level span carrying the four A2A correlation ids.
pub fn task_span(
    task_id: &str,
    session_id: &str,
    caller_id: &str,
    agent_id: &str,
) -> tracing::Span {
    tracing::info_span!(
        "task",
        task_id = %task_id,
        session_id = %session_id,
        caller_id = %caller_id,
        agent_id = %agent_id,
    )
}

#[derive(Clone, Debug, Default)]
pub struct LabelVocabulary {
    pub agents: HashSet<String>,
    pub models: HashSet<String>,
    pub efforts: HashSet<String>,
}

#[derive(Default)]
pub struct TurnDedupe {
    seen: Mutex<(HashSet<String>, HashSet<String>, HashSet<String>)>,
}

impl TurnDedupe {
    pub fn mark_finished(&self, turn_id: &bridge_core::ids::TurnId) -> bool {
        let mut lock = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        lock.0.insert(turn_id.as_str().to_string())
    }

    pub fn mark_usage(&self, turn_id: &bridge_core::ids::TurnId) -> bool {
        let mut lock = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        lock.1.insert(turn_id.as_str().to_string())
    }

    pub fn mark_workflow(&self, attempt_id: &bridge_core::ids::AttemptId) -> bool {
        let mut lock = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        lock.2.insert(attempt_id.as_str().to_string())
    }

    pub fn seed_finished(&self, turn_id: &bridge_core::ids::TurnId) {
        let mut lock = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        lock.0.insert(turn_id.as_str().to_string());
    }

    pub fn seed_usage(&self, turn_id: &bridge_core::ids::TurnId) {
        let mut lock = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        lock.1.insert(turn_id.as_str().to_string());
    }
}

#[derive(Clone)]
pub struct DropCounter {
    counter: Option<IntCounterVec>,
}

impl DropCounter {
    fn new(counter: IntCounterVec) -> Self {
        Self {
            counter: Some(counter),
        }
    }

    pub fn disabled() -> Self {
        Self { counter: None }
    }

    pub fn observe(&self, sink: &str) {
        if let Some(counter) = &self.counter {
            counter
                .with_label_values(&[normalize_sink_label(sink)])
                .inc();
        }
    }
}

fn normalize_sink_label(sink: &str) -> &str {
    match sink {
        "turn_log" => "turn_log",
        "turnlog" => "turn_log",
        "prometheus" => "prometheus",
        _ => "other",
    }
}

type NowMs = Arc<dyn Fn() -> i64 + Send + Sync>;

enum TurnLogCommand {
    Finished(TurnLogFinished),
    Finalized(TurnLogFinalized),
    Flush(oneshot::Sender<()>),
}

pub struct TurnLogObserver {
    tx: Option<mpsc::Sender<TurnLogCommand>>,
    dropped: DropCounter,
    now_ms: NowMs,
}

impl TurnLogObserver {
    pub fn new(
        store: Arc<dyn TaskStore>,
        dropped: DropCounter,
        capacity: usize,
        now_ms: NowMs,
    ) -> Self {
        if capacity == 0 {
            return Self {
                tx: None,
                dropped,
                now_ms,
            };
        }
        let (tx, mut rx) = mpsc::channel(capacity);
        let dropped_for_task = dropped.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    TurnLogCommand::Finished(row) => {
                        if store.upsert_turn_finished(&row).await.is_err() {
                            dropped_for_task.observe("turn_log");
                        }
                    }
                    TurnLogCommand::Finalized(row) => {
                        if store.finalize_turn_usage(&row).await.is_err() {
                            dropped_for_task.observe("turn_log");
                        }
                    }
                    TurnLogCommand::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self {
            tx: Some(tx),
            dropped,
            now_ms,
        }
    }

    pub async fn flush(&self) {
        let Some(tx) = &self.tx else {
            return;
        };
        let (done_tx, done_rx) = oneshot::channel();
        if tx.send(TurnLogCommand::Flush(done_tx)).await.is_ok() {
            let _ = done_rx.await;
        }
    }

    fn try_send(&self, cmd: TurnLogCommand) {
        let Some(tx) = &self.tx else {
            self.dropped.observe("turn_log");
            return;
        };
        if tx.try_send(cmd).is_err() {
            self.dropped.observe("turn_log");
        }
    }
}

impl Observer for TurnLogObserver {
    fn record(&self, e: &ObsEvent<'_>) {
        match e {
            ObsEvent::TurnFinished {
                ctx,
                latency,
                ttft,
                outcome,
            } => {
                let completed_ms = (self.now_ms)();
                let latency_ms = latency.as_millis() as i64;
                self.try_send(TurnLogCommand::Finished(TurnLogFinished {
                    ctx: (*ctx).clone(),
                    started_ms: completed_ms.saturating_sub(latency_ms),
                    completed_ms,
                    latency: *latency,
                    ttft: *ttft,
                    outcome: (*outcome).clone(),
                }));
            }
            ObsEvent::UsageFinalized { ctx, usage, fin } => {
                if *fin != UsageFinalization::TurnFinal {
                    return;
                }
                self.try_send(TurnLogCommand::Finalized(TurnLogFinalized {
                    ctx: (*ctx).clone(),
                    finalization: match *usage {
                        Some(usage) => TurnUsageFinalization::Usage(UsageSnapshot::clone(usage)),
                        None => TurnUsageFinalization::NoUsage,
                    },
                }));
            }
            ObsEvent::TaskStarted { .. }
            | ObsEvent::TaskFinished { .. }
            | ObsEvent::NodeStarted { .. }
            | ObsEvent::NodeFinished { .. }
            | ObsEvent::TurnStarted { .. }
            | ObsEvent::QueueChanged { .. } => {}
        }
    }
}

pub struct MetricsEndpoint {
    registry: Registry,
}

impl MetricsEndpoint {
    pub fn render(&self) -> Result<String, prometheus::Error> {
        let families = self.registry.gather();
        let mut buf = Vec::new();
        TextEncoder::new().encode(&families, &mut buf)?;
        Ok(String::from_utf8(buf).unwrap_or_default())
    }
}

pub struct PrometheusObserver {
    registry: Registry,
    vocab: LabelVocabulary,
    dedupe: Arc<TurnDedupe>,
    turns_total: CounterVec,
    turn_duration: HistogramVec,
    turn_ttft: HistogramVec,
    turns_in_flight: IntGauge,
    /// Active lifecycle identities keep duplicate/missing events from skewing the gauge.
    active_turns: Mutex<HashSet<String>>,
    queue_depth: IntGauge,
    queue_wait: HistogramVec,
    cost_total: CounterVec,
    cost_dropped: IntCounterVec,
    tokens_total: IntCounterVec,
    dropped_total: IntCounterVec,
    workflow_metrics: WorkflowMetrics,
}

impl PrometheusObserver {
    pub fn new(vocab: LabelVocabulary) -> Result<Self, prometheus::Error> {
        Self::new_with_workflow_vocabulary(vocab, WorkflowLabelVocabulary::default())
    }

    pub fn new_with_workflow_vocabulary(
        vocab: LabelVocabulary,
        workflow_vocabulary: WorkflowLabelVocabulary,
    ) -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let turns_total = CounterVec::new(
            Opts::new(
                "bridge_turns_total",
                "Completed turns by bounded dimensions",
            ),
            &["agent", "model", "effort", "outcome"],
        )?;
        let buckets = vec![
            0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
        ];
        let turn_duration = HistogramVec::new(
            HistogramOpts::new("bridge_turn_duration_seconds", "Turn latency")
                .buckets(buckets.clone()),
            &["agent", "model"],
        )?;
        let turn_ttft = HistogramVec::new(
            HistogramOpts::new("bridge_turn_ttft_seconds", "Turn time to first token"),
            &["agent"],
        )?;
        let turns_in_flight = IntGauge::new(
            "bridge_turns_in_flight",
            "Currently running agent turns across all execution surfaces",
        )?;
        let queue_depth = IntGauge::new("bridge_queue_depth", "Queued batch admissions")?;
        let queue_wait = HistogramVec::new(
            HistogramOpts::new("bridge_queue_wait_seconds", "Queue wait duration"),
            &[],
        )?;
        let cost_total = CounterVec::new(
            Opts::new("bridge_turn_cost_total", "Per-turn cost by currency"),
            &["agent", "model", "currency"],
        )?;
        let cost_dropped = IntCounterVec::new(
            Opts::new(
                "bridge_turn_cost_dropped_total",
                "Costs dropped because currency was invalid",
            ),
            &["agent"],
        )?;
        let tokens_total = IntCounterVec::new(
            Opts::new("bridge_turn_tokens_total", "Per-turn token totals"),
            &["agent", "kind"],
        )?;
        let dropped_total = IntCounterVec::new(
            Opts::new("bridge_observer_dropped_total", "Observer sink drops"),
            &["sink"],
        )?;

        for collector in [
            Box::new(turns_total.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(turn_duration.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(turn_ttft.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(turns_in_flight.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(queue_depth.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(queue_wait.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(cost_total.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(cost_dropped.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(tokens_total.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(dropped_total.clone()) as Box<dyn prometheus::core::Collector>,
        ] {
            registry.register(collector)?;
        }
        let workflow_metrics =
            WorkflowMetrics::new_with_registry(registry.clone(), workflow_vocabulary)?;

        Ok(Self {
            registry,
            vocab,
            dedupe: Arc::new(TurnDedupe::default()),
            turns_total,
            turn_duration,
            turn_ttft,
            turns_in_flight,
            active_turns: Mutex::new(HashSet::new()),
            queue_depth,
            queue_wait,
            cost_total,
            cost_dropped,
            tokens_total,
            dropped_total,
            workflow_metrics,
        })
    }

    pub fn workflow_metrics(&self) -> &WorkflowMetrics {
        &self.workflow_metrics
    }

    pub fn endpoint(&self) -> MetricsEndpoint {
        MetricsEndpoint {
            registry: self.registry.clone(),
        }
    }

    pub fn drop_counter(&self) -> DropCounter {
        DropCounter::new(self.dropped_total.clone())
    }

    pub fn dedupe(&self) -> Arc<TurnDedupe> {
        Arc::clone(&self.dedupe)
    }

    pub fn rebuild_from_turn_log(&self, rows: &[bridge_core::task_store::TurnLogRow]) {
        for row in rows {
            let ctx = bridge_core::ports::TurnContext {
                turn_id: row.turn_id.clone(),
                session_id: row.session_id.clone(),
                task_id: row.task_id.clone(),
                workflow: row.workflow.clone(),
                node: row.node.clone(),
                attempt: row.attempt,
                agent: row.agent.clone(),
                model: row.model.clone(),
                effort: row.effort.clone(),
                mode: row.mode.clone(),
                prompt_id: row.prompt_id.clone(),
                traceparent: row.traceparent.clone(),
            };
            let outcome = match row.outcome.as_deref() {
                Some("success") => TurnOutcome::Success,
                Some("canceled") => TurnOutcome::Canceled,
                Some("failed") => TurnOutcome::Failed(match row.failure_class.as_deref() {
                    Some("agent_crashed") => FailureClass::AgentCrashed,
                    Some("timed_out") => FailureClass::TimedOut,
                    Some("overloaded") => FailureClass::Overloaded,
                    Some("config") => FailureClass::Config,
                    Some("transport") => FailureClass::Transport,
                    _ => FailureClass::Other,
                }),
                _ => continue,
            };

            let (agent, model, effort) = self.labels(&ctx);
            self.turns_total
                .with_label_values(&[&agent, &model, &effort, outcome_label(&outcome)])
                .inc();
            if let Some(ms) = row.latency_ms {
                self.turn_duration
                    .with_label_values(&[&agent, &model])
                    .observe(ms as f64 / 1000.0);
            }
            if let Some(ms) = row.ttft_ms {
                self.turn_ttft
                    .with_label_values(&[&agent])
                    .observe(ms as f64 / 1000.0);
            }

            for (kind, value) in [
                ("input", row.input_tokens),
                ("output", row.output_tokens),
                ("thought", row.thought_tokens),
                ("cached_read", row.cached_read_tokens),
                ("cached_write", row.cached_write_tokens),
            ] {
                if let Some(value) = value.filter(|v| *v > 0) {
                    self.tokens_total
                        .with_label_values(&[&agent, kind])
                        .inc_by(value);
                }
            }

            match (&row.cost_amount, &row.cost_currency) {
                (Some(amount), Some(currency)) if valid_iso4217(currency) => {
                    self.cost_total
                        .with_label_values(&[&agent, &model, currency])
                        .inc_by(amount.max(0.0));
                }
                (Some(_), _) => self.cost_dropped.with_label_values(&[&agent]).inc(),
                _ => {}
            }

            self.dedupe.seed_finished(&row.turn_id);
            if row.usage_finalized_ms.is_some()
                && matches!(row.usage_finalization_kind.as_str(), "usage" | "no_usage")
            {
                self.dedupe.seed_usage(&row.turn_id);
            }
        }
    }
    pub fn rebuild_from_workflow_history(
        &self,
        rows: &[bridge_core::workflow_history::CompletedAttempt],
    ) {
        for row in rows {
            let projected = bridge_core::workflow_history::compatibility_project_completed(row);
            let row = projected.as_ref();
            if !self
                .dedupe
                .mark_workflow(&row.reservation.identity.attempt_id)
            {
                continue;
            }
            self.workflow_metrics
                .record_terminal(&WorkflowMetricSample {
                    workflow: &row.reservation.workflow,
                    task_class: &row.reservation.task_class,
                    surface: row.reservation.surface.as_str(),
                    policy: &row.reservation.policy,
                    outcome: &row.terminal.outcome,
                    telemetry_complete: row.terminal.telemetry_complete,
                    work_seconds: row.terminal.work_ms as f64 / 1000.0,
                    end_to_end_seconds: row.terminal.end_to_end_ms as f64 / 1000.0,
                });
        }
    }

    fn labels(&self, ctx: &TurnContext) -> (String, String, String) {
        (
            bounded_label(Some(ctx.agent.as_str()), &self.vocab.agents),
            bounded_label(ctx.model.as_deref(), &self.vocab.models),
            bounded_label(ctx.effort.as_deref(), &self.vocab.efforts),
        )
    }

    fn add_tokens(&self, agent: &str, usage: &UsageSnapshot) {
        let Some(TerminalUsage {
            input_tokens,
            output_tokens,
            thought_tokens,
            cached_read_tokens,
            cached_write_tokens,
            ..
        }) = usage.terminal.as_ref()
        else {
            return;
        };
        for (kind, value) in [
            ("input", input_tokens.unwrap_or(0)),
            ("output", output_tokens.unwrap_or(0)),
            ("thought", thought_tokens.unwrap_or(0)),
            ("cached_read", cached_read_tokens.unwrap_or(0)),
            ("cached_write", cached_write_tokens.unwrap_or(0)),
        ] {
            if value > 0 {
                self.tokens_total
                    .with_label_values(&[agent, kind])
                    .inc_by(value);
            }
        }
    }

    fn set_turn_active(&self, ctx: &TurnContext, active: bool) {
        let mut turns = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        let changed = if active {
            turns.insert(ctx.turn_id.as_str().to_string())
        } else {
            turns.remove(ctx.turn_id.as_str())
        };
        if changed {
            self.turns_in_flight
                .set(i64::try_from(turns.len()).unwrap_or(i64::MAX));
        }
    }
}

impl Observer for PrometheusObserver {
    fn record(&self, e: &ObsEvent<'_>) {
        match e {
            ObsEvent::TurnStarted { ctx } => self.set_turn_active(ctx, true),
            ObsEvent::TurnFinished {
                ctx,
                latency,
                ttft,
                outcome,
            } => {
                // Clear liveness before recording secondary completion metrics, so a sink failure cannot
                // strand the drain signal after the execution owner has emitted its terminal event.
                self.set_turn_active(ctx, false);
                let (agent, model, effort) = self.labels(ctx);
                self.turns_total
                    .with_label_values(&[&agent, &model, &effort, outcome_label(outcome)])
                    .inc();
                self.turn_duration
                    .with_label_values(&[&agent, &model])
                    .observe(latency.as_secs_f64());
                if let Some(ttft) = ttft {
                    self.turn_ttft
                        .with_label_values(&[&agent])
                        .observe(ttft.as_secs_f64());
                }
            }
            ObsEvent::QueueChanged { queued, wait, .. } => {
                self.queue_depth.set(*queued as i64);
                if let Some(wait) = wait {
                    self.queue_wait
                        .with_label_values(&[])
                        .observe(wait.as_secs_f64());
                }
            }
            ObsEvent::UsageFinalized { ctx, usage, fin } => {
                if *fin != UsageFinalization::TurnFinal {
                    return;
                }
                let Some(usage) = *usage else {
                    return;
                };
                let (agent, model, _) = self.labels(ctx);
                self.add_tokens(&agent, usage);
                match usage.cost.as_ref() {
                    Some(cost) if valid_iso4217(&cost.currency) => {
                        self.cost_total
                            .with_label_values(&[&agent, &model, &cost.currency])
                            .inc_by(cost.amount.max(0.0));
                    }
                    Some(_) => self.cost_dropped.with_label_values(&[&agent]).inc(),
                    None => {}
                }
            }
            ObsEvent::TaskStarted { .. }
            | ObsEvent::TaskFinished { .. }
            | ObsEvent::NodeStarted { .. }
            | ObsEvent::NodeFinished { .. } => {}
        }
    }

    fn record_workflow(&self, event: &WorkflowObsEvent<'_>) {
        match event {
            WorkflowObsEvent::Started {
                task_class,
                surface,
            } => {
                self.workflow_metrics.set_in_flight(task_class, surface, 1);
            }
            WorkflowObsEvent::Finished {
                attempt_id,
                workflow,
                task_class,
                surface,
                policy,
                outcome,
                telemetry_complete,
                work_seconds,
                end_to_end_seconds,
            } => {
                self.workflow_metrics.set_in_flight(task_class, surface, -1);
                if !self.dedupe.mark_workflow(attempt_id) {
                    return;
                }
                self.workflow_metrics
                    .record_terminal(&WorkflowMetricSample {
                        workflow,
                        task_class,
                        surface,
                        policy,
                        outcome,
                        telemetry_complete: *telemetry_complete,
                        work_seconds: *work_seconds,
                        end_to_end_seconds: *end_to_end_seconds,
                    });
            }
            WorkflowObsEvent::Stopped {
                task_class,
                surface,
            } => {
                self.workflow_metrics.set_in_flight(task_class, surface, -1);
            }
            WorkflowObsEvent::TelemetryUnavailable { reason } => {
                self.workflow_metrics.record_telemetry_unavailable(*reason);
            }
        }
    }
}

fn bounded_label(v: Option<&str>, allowed: &HashSet<String>) -> String {
    match v {
        Some(s) if allowed.contains(s) => s.to_string(),
        _ => "other".to_string(),
    }
}

fn outcome_label(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Success => "success",
        TurnOutcome::Canceled => "canceled",
        TurnOutcome::Failed(FailureClass::AgentCrashed) => "failed_agent_crashed",
        TurnOutcome::Failed(FailureClass::TimedOut) => "failed_timed_out",
        TurnOutcome::Failed(FailureClass::Overloaded) => "failed_overloaded",
        TurnOutcome::Failed(FailureClass::Config) => "failed_config",
        TurnOutcome::Failed(FailureClass::Transport) => "failed_transport",
        TurnOutcome::Failed(FailureClass::Other) => "failed_other",
    }
}

fn valid_iso4217(code: &str) -> bool {
    // Best-effort membership in the active ISO 4217 alphabetic codes (~2025 snapshot).
    // Format-only validation is insufficient — well-formed but fake codes like ZZZ would
    // silently sum into cost totals; the acceptance criteria requires a real membership
    // check. This is NOT a real-time mirror of the SIX List One register: the goal is to
    // reject non-currency garbage, not to track transitional edits (e.g. the XCG/ANG
    // Caribbean-guilder swap or euro-adoption retirements). Every currency any bridged
    // agent realistically bills in (USD and the major set) is present; the long tail is a
    // documented follow-up. Keep sorted (binary_search).
    const CODES: &[&str] = &[
        "AED", "AFN", "ALL", "AMD", "ANG", "AOA", "ARS", "AUD", "AWG", "AZN", "BAM", "BBD", "BDT",
        "BGN", "BHD", "BIF", "BMD", "BND", "BOB", "BOV", "BRL", "BSD", "BTN", "BWP", "BYN", "BZD",
        "CAD", "CDF", "CHE", "CHF", "CHW", "CLF", "CLP", "CNY", "COP", "COU", "CRC", "CUP", "CVE",
        "CZK", "DJF", "DKK", "DOP", "DZD", "EGP", "ERN", "ETB", "EUR", "FJD", "FKP", "GBP", "GEL",
        "GHS", "GIP", "GMD", "GNF", "GTQ", "GYD", "HKD", "HNL", "HTG", "HUF", "IDR", "ILS", "INR",
        "IQD", "IRR", "ISK", "JMD", "JOD", "JPY", "KES", "KGS", "KHR", "KMF", "KPW", "KRW", "KWD",
        "KYD", "KZT", "LAK", "LBP", "LKR", "LRD", "LSL", "LYD", "MAD", "MDL", "MGA", "MKD", "MMK",
        "MNT", "MOP", "MRU", "MUR", "MVR", "MWK", "MXN", "MXV", "MYR", "MZN", "NAD", "NGN", "NIO",
        "NOK", "NPR", "NZD", "OMR", "PAB", "PEN", "PGK", "PHP", "PKR", "PLN", "PYG", "QAR", "RON",
        "RSD", "RUB", "RWF", "SAR", "SBD", "SCR", "SDG", "SEK", "SGD", "SHP", "SLE", "SOS", "SRD",
        "SSP", "STN", "SVC", "SYP", "SZL", "THB", "TJS", "TMT", "TND", "TOP", "TRY", "TTD", "TWD",
        "TZS", "UAH", "UGX", "USD", "USN", "UYI", "UYU", "UYW", "UZS", "VED", "VES", "VND", "VUV",
        "WST", "XAF", "XAG", "XAU", "XBA", "XBB", "XBC", "XBD", "XCD", "XDR", "XOF", "XPD", "XPF",
        "XPT", "XSU", "XTS", "XUA", "XXX", "YER", "ZAR", "ZMW", "ZWG",
    ];
    CODES.binary_search(&code).is_ok()
}

#[cfg(test)]
mod obs_port_tests {
    use super::*;
    use bridge_core::ids::{ContextId, TurnId};
    use bridge_core::orch::{TerminalUsage, UsageCost, UsageSnapshot};
    use bridge_core::ports::{TraceParent, TurnContext, TurnOutcome, UsageFinalization};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn noop_observer_accepts_turn_lifecycle_events() {
        let observer = NoopObserver;
        let ctx = TurnContext {
            turn_id: TurnId::parse("turn-1").unwrap(),
            session_id: ContextId::parse("ctx-1").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("eval/smoke".to_string()),
            traceparent: TraceParent::parse_header_value(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            ),
        };
        observer.record(&ObsEvent::TaskStarted { ctx: &ctx });
        observer.record(&ObsEvent::NodeStarted { ctx: &ctx });
        observer.record(&ObsEvent::TurnStarted { ctx: &ctx });
        observer.record(&ObsEvent::TurnFinished {
            ctx: &ctx,
            latency: Duration::from_millis(7),
            ttft: Some(Duration::from_millis(2)),
            outcome: &TurnOutcome::Success,
        });
    }

    #[test]
    fn traceparent_parses_roundtrips_and_rejects_malformed() {
        let raw = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let parsed = TraceParent::parse_header_value(raw).unwrap();
        assert_eq!(parsed.to_header_value(), raw);
        assert!(TraceParent::parse_header_value("00-not-hex-00f067aa0ba902b7-01").is_none());
        assert!(TraceParent::parse_header_value(
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        )
        .is_none());
        assert!(TraceParent::parse_header_value(
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01"
        )
        .is_none());
    }

    #[test]
    fn fanout_record_catches_panics_and_continues() {
        struct PanickingSink;
        impl Observer for PanickingSink {
            fn record(&self, _e: &ObsEvent<'_>) {
                panic!("simulated panic");
            }
        }

        struct RecordingSink {
            count: AtomicUsize,
        }
        impl Observer for RecordingSink {
            fn record(&self, _e: &ObsEvent<'_>) {
                self.count.fetch_add(1, Ordering::SeqCst);
            }
        }

        let panicking = Arc::new(PanickingSink);
        let recording = Arc::new(RecordingSink {
            count: AtomicUsize::new(0),
        });
        let observer = FanoutObserver::new(vec![panicking, recording.clone()]);

        let ctx = TurnContext {
            turn_id: TurnId::parse("turn-1").unwrap(),
            session_id: ContextId::parse("ctx-1").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("eval/smoke".to_string()),
            traceparent: None,
        };

        observer.record(&ObsEvent::TaskStarted { ctx: &ctx });
        assert_eq!(recording.count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dedup_observer_forwards_turn_finished_and_usage_finalized_once() {
        struct RecordingSink {
            turn_events: AtomicUsize,
            usage_events: AtomicUsize,
        }
        impl Observer for RecordingSink {
            fn record(&self, _e: &ObsEvent<'_>) {
                match _e {
                    ObsEvent::TurnFinished { .. } => {
                        self.turn_events.fetch_add(1, Ordering::SeqCst);
                    }
                    ObsEvent::UsageFinalized { .. } => {
                        self.usage_events.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        }

        let first = Arc::new(RecordingSink {
            turn_events: AtomicUsize::new(0),
            usage_events: AtomicUsize::new(0),
        });
        let fanout = FanoutObserver::new(vec![first.clone()]);
        let observer = DedupObserver::new(Arc::new(fanout));
        let outcome = TurnOutcome::Success;

        let ctx = TurnContext {
            turn_id: TurnId::parse("turn-dedup").unwrap(),
            session_id: ContextId::parse("ctx-1").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("eval/smoke".to_string()),
            traceparent: None,
        };

        let event = ObsEvent::TurnFinished {
            ctx: &ctx,
            latency: Duration::from_millis(25),
            ttft: Some(Duration::from_millis(5)),
            outcome: &outcome,
        };
        let usage = UsageSnapshot {
            used: Some(1),
            size: Some(1),
            cost: Some(UsageCost {
                amount: 0.25,
                currency: "USD".to_string(),
            }),
            terminal: Some(TerminalUsage {
                total_tokens: 3,
                input_tokens: Some(1),
                output_tokens: Some(2),
                thought_tokens: None,
                cached_read_tokens: None,
                cached_write_tokens: None,
            }),
            at_ms: 0,
        };

        observer.record(&event);
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &ctx,
            usage: Some(&usage),
            fin: UsageFinalization::TurnFinal,
        });
        observer.record(&event);
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &ctx,
            usage: Some(&usage),
            fin: UsageFinalization::TurnFinal,
        });

        assert_eq!(first.turn_events.load(Ordering::SeqCst), 1);
        assert_eq!(first.usage_events.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dedup_observer_non_turn_final_usage_does_not_suppress_turn_final_barrier() {
        struct RecordingSink {
            usage_events: AtomicUsize,
        }
        impl Observer for RecordingSink {
            fn record(&self, e: &ObsEvent<'_>) {
                if matches!(e, ObsEvent::UsageFinalized { .. }) {
                    self.usage_events.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let sink = Arc::new(RecordingSink {
            usage_events: AtomicUsize::new(0),
        });
        let observer = DedupObserver::new(sink.clone());
        let ctx = TurnContext {
            turn_id: TurnId::parse("turn-dedup-scope").unwrap(),
            session_id: ContextId::parse("ctx-dedup-scope").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("eval/smoke".to_string()),
            traceparent: None,
        };
        let usage = UsageSnapshot {
            used: Some(1),
            size: Some(1),
            cost: None,
            terminal: Some(TerminalUsage {
                total_tokens: 3,
                input_tokens: Some(1),
                output_tokens: Some(2),
                thought_tokens: None,
                cached_read_tokens: None,
                cached_write_tokens: None,
            }),
            at_ms: 0,
        };

        observer.record(&ObsEvent::UsageFinalized {
            ctx: &ctx,
            usage: Some(&usage),
            fin: UsageFinalization::Partial,
        });
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &ctx,
            usage: None,
            fin: UsageFinalization::TurnFinal,
        });

        assert_eq!(sink.usage_events.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn drop_counter_labels_are_bounded() {
        let observer = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let drop_counter = observer.drop_counter();
        drop_counter.observe("turn_log");
        drop_counter.observe("unknown");

        let out = observer.endpoint().render().unwrap();
        assert!(out.contains("bridge_observer_dropped_total{sink=\"turn_log\"} 1"));
        assert!(out.contains("bridge_observer_dropped_total{sink=\"other\"} 1"));
    }
}

#[cfg(test)]
mod turn_log_observer_tests {
    use super::*;
    use bridge_core::ids::{ContextId, TurnId};
    use bridge_core::orch::{TerminalUsage, UsageCost, UsageSnapshot};
    use bridge_core::ports::{ObsEvent, Observer, TurnContext, TurnOutcome, UsageFinalization};
    use bridge_core::task_store::{MemoryTaskStore, TaskStore};
    use std::sync::Arc;
    use std::time::Duration;

    fn ctx(turn: &str) -> TurnContext {
        TurnContext {
            turn_id: TurnId::parse(turn).unwrap(),
            session_id: ContextId::parse("ctx-log").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("prompt/log".to_string()),
            traceparent: None,
        }
    }

    #[tokio::test]
    async fn turn_log_observer_writes_finished_then_usage_off_path() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let observer = TurnLogObserver::new(
            store.clone(),
            DropCounter::disabled(),
            8,
            Arc::new(|| 10_000),
        );
        let c = ctx("turn-log-1");
        let outcome = TurnOutcome::Success;
        observer.record(&ObsEvent::TurnFinished {
            ctx: &c,
            latency: Duration::from_millis(250),
            ttft: Some(Duration::from_millis(50)),
            outcome: &outcome,
        });
        let usage = UsageSnapshot {
            used: Some(1),
            size: Some(2),
            cost: Some(UsageCost {
                amount: 0.12,
                currency: "USD".to_string(),
            }),
            terminal: Some(TerminalUsage {
                total_tokens: 3,
                input_tokens: Some(1),
                output_tokens: Some(2),
                thought_tokens: None,
                cached_read_tokens: None,
                cached_write_tokens: None,
            }),
            at_ms: 10_001,
        };
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c,
            usage: Some(&usage),
            fin: UsageFinalization::TurnFinal,
        });
        observer.flush().await;

        let rows = store.turn_log_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].turn_id.as_str(), "turn-log-1");
        assert_eq!(rows[0].started_ms, Some(9_750));
        assert_eq!(rows[0].completed_ms, Some(10_000));
        assert_eq!(rows[0].latency_ms, Some(250));
        assert_eq!(rows[0].ttft_ms, Some(50));
        assert_eq!(rows[0].input_tokens, Some(1));
        assert_eq!(rows[0].cost_currency.as_deref(), Some("USD"));
    }

    #[tokio::test]
    async fn turn_log_observer_drops_when_queue_full_without_blocking() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let prom = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let observer = TurnLogObserver::new(store, prom.drop_counter(), 0, Arc::new(|| 1));
        let c = ctx("turn-log-drop");
        let outcome = TurnOutcome::Success;
        observer.record(&ObsEvent::TurnFinished {
            ctx: &c,
            latency: Duration::from_millis(1),
            ttft: None,
            outcome: &outcome,
        });
        let out = prom.endpoint().render().unwrap();
        assert!(out.contains("bridge_observer_dropped_total{sink=\"turn_log\"} 1"));
    }

    #[tokio::test]
    async fn turn_log_observer_flush_waits_for_barrier_on_full_queue() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let observer = TurnLogObserver::new(
            store.clone(),
            DropCounter::disabled(),
            1,
            Arc::new(|| 10_000),
        );
        let c = ctx("turn-log-flush-capacity-1");
        let outcome = TurnOutcome::Success;
        observer.record(&ObsEvent::TurnFinished {
            ctx: &c,
            latency: Duration::from_millis(250),
            ttft: None,
            outcome: &outcome,
        });
        observer.flush().await;

        let rows = store.turn_log_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].turn_id.as_str(), "turn-log-flush-capacity-1");
    }
}

#[cfg(test)]
mod rebuild_tests {
    use super::*;
    use bridge_core::ids::{ContextId, TurnId};
    use bridge_core::task_store::TurnLogRow;

    fn rebuild_row(turn: &str) -> TurnLogRow {
        TurnLogRow {
            turn_id: TurnId::parse(turn).unwrap(),
            session_id: ContextId::parse(format!("ctx-{turn}")).unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("prompt-a".to_string()),
            started_ms: Some(0),
            completed_ms: Some(1000),
            latency_ms: Some(1000),
            ttft_ms: Some(100),
            outcome: Some("success".to_string()),
            failure_class: None,
            total_tokens: None,
            input_tokens: None,
            output_tokens: None,
            thought_tokens: None,
            cached_read_tokens: None,
            cached_write_tokens: None,
            cost_amount: None,
            cost_currency: None,
            traceparent: None,
            usage_finalized_ms: None,
            usage_finalization_kind: "pending".to_string(),
        }
    }

    #[test]
    fn rebuild_from_turn_log_populates_counters_and_seeds_dedupe() {
        let prom = PrometheusObserver::new(LabelVocabulary {
            agents: ["codex".to_string()].into_iter().collect(),
            models: ["gpt-5.5".to_string()].into_iter().collect(),
            efforts: ["high".to_string()].into_iter().collect(),
        })
        .unwrap();
        prom.rebuild_from_turn_log(&[TurnLogRow {
            turn_id: TurnId::parse("turn-boot").unwrap(),
            session_id: ContextId::parse("ctx-boot").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            effort: Some("high".to_string()),
            mode: None,
            prompt_id: Some("prompt-a".to_string()),
            started_ms: Some(0),
            completed_ms: Some(1000),
            latency_ms: Some(1000),
            ttft_ms: Some(100),
            outcome: Some("success".to_string()),
            failure_class: None,
            total_tokens: None,
            input_tokens: Some(10),
            output_tokens: Some(20),
            thought_tokens: None,
            cached_read_tokens: None,
            cached_write_tokens: None,
            cost_amount: Some(0.5),
            cost_currency: Some("USD".to_string()),
            traceparent: None,
            usage_finalized_ms: Some(1001),
            usage_finalization_kind: "usage".to_string(),
        }]);

        let out = prom.endpoint().render().unwrap();
        assert!(out.contains("bridge_turns_total{agent=\"codex\",effort=\"high\",model=\"gpt-5.5\",outcome=\"success\"} 1"));
        assert!(out.contains(
            "bridge_turn_cost_total{agent=\"codex\",currency=\"USD\",model=\"gpt-5.5\"} 0.5"
        ));
        assert!(!prom
            .dedupe()
            .mark_usage(&TurnId::parse("turn-boot").unwrap()));
    }

    #[test]
    fn prometheus_rebuild_seeds_explicit_no_usage_finalization() {
        let prom = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let mut row = rebuild_row("turn-no-usage");
        row.usage_finalized_ms = Some(2_000);
        row.usage_finalization_kind = "no_usage".to_string();
        prom.rebuild_from_turn_log(std::slice::from_ref(&row));

        assert!(!prom.dedupe().mark_usage(&row.turn_id));
        let out = prom.endpoint().render().unwrap();
        assert!(!out.contains("bridge_turn_tokens_total{"));
        assert!(!out.contains("bridge_turn_cost_total{"));
    }

    #[test]
    fn prometheus_rebuild_keeps_pending_finalization_replayable() {
        let prom = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let row = rebuild_row("turn-pending-finalization");
        prom.rebuild_from_turn_log(std::slice::from_ref(&row));

        assert!(!prom.dedupe().mark_finished(&row.turn_id));
        assert!(prom.dedupe().mark_usage(&row.turn_id));
    }

    #[test]
    fn prometheus_rebuild_sentinel_finalization_seeds_dedupe_without_retention_eligibility() {
        let prom = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let mut row = rebuild_row("turn-sentinel-finalization");
        row.usage_finalized_ms = Some(bridge_core::task_store::RETENTION_NEVER_ELIGIBLE_MS);
        row.usage_finalization_kind = "no_usage".to_string();
        prom.rebuild_from_turn_log(std::slice::from_ref(&row));

        assert!(!prom.dedupe().mark_usage(&row.turn_id));
        assert_eq!(
            row.usage_finalized_ms,
            Some(bridge_core::task_store::RETENTION_NEVER_ELIGIBLE_MS)
        );
    }

    #[test]
    fn seed_finished_without_usage_does_not_suppress_replayed_usage_finalized() {
        let dedupe = TurnDedupe::default();
        let turn_id = TurnId::parse("turn-partial").unwrap();
        // Seed only finished (no usage on the row — crashed between finished-write and usage-write).
        dedupe.seed_finished(&turn_id);
        // mark_finished returns false (already seeded) — duplicate TurnFinished suppressed.
        assert!(
            !dedupe.mark_finished(&turn_id),
            "TurnFinished must be suppressed for a seeded turn"
        );
        // mark_usage returns true (NOT seeded) — replayed UsageFinalized IS delivered.
        assert!(
            dedupe.mark_usage(&turn_id),
            "UsageFinalized must NOT be suppressed for a finished-only seeded turn"
        );
    }
}

#[cfg(test)]
mod prometheus_tests {
    use super::*;
    use bridge_core::ids::{ContextId, TurnId};
    use bridge_core::orch::{TerminalUsage, UsageCost, UsageSnapshot};
    use bridge_core::ports::{ObsEvent, TurnContext, TurnOutcome, UsageFinalization};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    fn ctx(turn: &str, agent: &str, model: Option<&str>, effort: Option<&str>) -> TurnContext {
        TurnContext {
            turn_id: TurnId::parse(turn).unwrap(),
            session_id: ContextId::parse("ctx-1").unwrap(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: agent.to_string(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            mode: None,
            prompt_id: Some("prompt-a".to_string()),
            traceparent: None,
        }
    }

    fn in_flight(observer: &PrometheusObserver) -> i64 {
        observer
            .endpoint()
            .render()
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("bridge_turns_in_flight "))
            .expect("in-flight gauge is registered")
            .parse()
            .expect("in-flight gauge is an integer")
    }

    #[test]
    fn prometheus_tracks_all_turn_lifecycles_idempotently() {
        let observer = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let first = ctx("turn-active-1", "codex", None, None);
        let second = ctx("turn-active-2", "claude", None, None);
        let unknown = ctx("turn-never-started", "kiro", None, None);
        let ok = TurnOutcome::Success;

        observer.record(&ObsEvent::TurnStarted { ctx: &first });
        observer.record(&ObsEvent::TurnStarted { ctx: &first });
        assert_eq!(in_flight(&observer), 1, "duplicate start counts once");

        observer.record(&ObsEvent::TurnStarted { ctx: &second });
        assert_eq!(in_flight(&observer), 2, "distinct direct turns both count");

        observer.record(&ObsEvent::QueueChanged {
            in_flight: 99,
            queued: 3,
            wait: None,
        });
        assert_eq!(
            in_flight(&observer),
            2,
            "batch admission state must not overwrite active-turn truth"
        );

        observer.record(&ObsEvent::TurnFinished {
            ctx: &unknown,
            latency: Duration::ZERO,
            ttft: None,
            outcome: &ok,
        });
        assert_eq!(in_flight(&observer), 2, "finish without start is a no-op");

        for _ in 0..2 {
            observer.record(&ObsEvent::TurnFinished {
                ctx: &first,
                latency: Duration::ZERO,
                ttft: None,
                outcome: &ok,
            });
        }
        assert_eq!(in_flight(&observer), 1, "duplicate finish decrements once");

        observer.record(&ObsEvent::TurnFinished {
            ctx: &second,
            latency: Duration::ZERO,
            ttft: None,
            outcome: &ok,
        });
        assert_eq!(in_flight(&observer), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn prometheus_active_turn_accounting_is_concurrency_safe() {
        const WORKERS: usize = 32;
        let observer = Arc::new(PrometheusObserver::new(LabelVocabulary::default()).unwrap());
        let started_count = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Barrier::new(WORKERS + 1));
        let release = Arc::new(tokio::sync::Barrier::new(WORKERS + 1));
        let mut handles = Vec::new();

        for index in 0..WORKERS {
            let observer = observer.clone();
            let started_count = started_count.clone();
            let started = started.clone();
            let release = release.clone();
            handles.push(tokio::spawn(async move {
                let turn = ctx(&format!("turn-concurrent-{index}"), "codex", None, None);
                let ok = TurnOutcome::Success;
                observer.record(&ObsEvent::TurnStarted { ctx: &turn });
                started_count.fetch_add(1, Ordering::SeqCst);
                started.wait().await;
                release.wait().await;
                observer.record(&ObsEvent::TurnFinished {
                    ctx: &turn,
                    latency: Duration::ZERO,
                    ttft: None,
                    outcome: &ok,
                });
            }));
        }

        tokio::time::timeout(Duration::from_secs(1), started.wait())
            .await
            .expect("every concurrent start must reach the accounting barrier");
        assert_eq!(started_count.load(Ordering::SeqCst), WORKERS);
        assert_eq!(in_flight(&observer), WORKERS as i64);
        tokio::time::timeout(Duration::from_secs(1), release.wait())
            .await
            .expect("every concurrent turn must reach release");
        tokio::time::timeout(Duration::from_secs(1), async {
            for handle in handles {
                handle.await.unwrap();
            }
        })
        .await
        .expect("every concurrent finish must complete");
        assert_eq!(in_flight(&observer), 0);
    }

    #[test]
    fn prometheus_records_turn_latency_usage_queue_and_currency_rules() {
        let observer = PrometheusObserver::new(LabelVocabulary {
            agents: ["codex".to_string()].into_iter().collect(),
            models: ["gpt-5.5".to_string()].into_iter().collect(),
            efforts: ["high".to_string()].into_iter().collect(),
        })
        .unwrap();
        let c = ctx("turn-1", "codex", Some("gpt-5.5"), Some("high"));
        let ok = TurnOutcome::Success;
        observer.record(&ObsEvent::QueueChanged {
            in_flight: 1,
            queued: 2,
            wait: Some(Duration::from_millis(250)),
        });
        observer.record(&ObsEvent::QueueChanged {
            in_flight: 4,
            queued: 9,
            wait: None,
        });
        observer.record(&ObsEvent::TurnFinished {
            ctx: &c,
            latency: Duration::from_millis(1500),
            ttft: Some(Duration::from_millis(100)),
            outcome: &ok,
        });
        let usage = UsageSnapshot {
            used: Some(10),
            size: Some(100),
            cost: Some(UsageCost {
                amount: 0.25,
                currency: "USD".to_string(),
            }),
            terminal: Some(TerminalUsage {
                total_tokens: 7,
                input_tokens: Some(3),
                output_tokens: Some(4),
                thought_tokens: Some(1),
                cached_read_tokens: Some(2),
                cached_write_tokens: Some(0),
            }),
            at_ms: 123,
        };
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c,
            usage: Some(&usage),
            fin: UsageFinalization::TurnFinal,
        });

        let c2 = ctx("turn-2", "codex", Some("gpt-5.5"), Some("high"));
        let bad_currency = UsageSnapshot {
            cost: Some(UsageCost {
                amount: 99.0,
                currency: "us".to_string(),
            }),
            terminal: None,
            used: None,
            size: None,
            at_ms: 124,
        };
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c2,
            usage: Some(&bad_currency),
            fin: UsageFinalization::TurnFinal,
        });

        let ars_currency = UsageSnapshot {
            cost: Some(UsageCost {
                amount: 1.5,
                currency: "ARS".to_string(),
            }),
            terminal: None,
            used: None,
            size: None,
            at_ms: 125,
        };
        let c3 = ctx("turn-3", "codex", Some("gpt-5.5"), Some("high"));
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c3,
            usage: Some(&ars_currency),
            fin: UsageFinalization::TurnFinal,
        });

        let us_currency = UsageSnapshot {
            cost: Some(UsageCost {
                amount: 2.0,
                currency: "".to_string(),
            }),
            terminal: None,
            used: None,
            size: None,
            at_ms: 126,
        };
        let c4 = ctx("turn-4", "codex", Some("gpt-5.5"), Some("high"));
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c4,
            usage: Some(&us_currency),
            fin: UsageFinalization::TurnFinal,
        });

        let empty_currency = UsageSnapshot {
            cost: Some(UsageCost {
                amount: 3.0,
                currency: "dollars".to_string(),
            }),
            terminal: None,
            used: None,
            size: None,
            at_ms: 127,
        };
        let c5 = ctx("turn-5", "codex", Some("gpt-5.5"), Some("high"));
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c5,
            usage: Some(&empty_currency),
            fin: UsageFinalization::TurnFinal,
        });

        // ZZZ is well-formed (3 uppercase ASCII) but not a real ISO-4217 code.
        let zzz_currency = UsageSnapshot {
            cost: Some(UsageCost {
                amount: 50.0,
                currency: "ZZZ".to_string(),
            }),
            terminal: None,
            used: None,
            size: None,
            at_ms: 128,
        };
        let c6 = ctx("turn-6", "codex", Some("gpt-5.5"), Some("high"));
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &c6,
            usage: Some(&zzz_currency),
            fin: UsageFinalization::TurnFinal,
        });

        let out = observer.endpoint().render().unwrap();
        assert!(out.contains("bridge_turns_total{agent=\"codex\",effort=\"high\",model=\"gpt-5.5\",outcome=\"success\"} 1"));
        assert!(
            out.contains("bridge_turn_duration_seconds_sum{agent=\"codex\",model=\"gpt-5.5\"} 1.5")
        );
        assert!(out.contains("bridge_turn_ttft_seconds_sum{agent=\"codex\"} 0.1"));
        assert!(out.contains("bridge_turns_in_flight 0"));
        assert!(out.contains("bridge_queue_depth 9"));
        assert!(out.contains("bridge_queue_wait_seconds_sum 0.25"));
        assert!(out.contains(
            "bridge_turn_cost_total{agent=\"codex\",currency=\"USD\",model=\"gpt-5.5\"} 0.25"
        ));
        assert!(out.contains(
            "bridge_turn_cost_total{agent=\"codex\",currency=\"ARS\",model=\"gpt-5.5\"} 1.5"
        ));
        // 3 invalid from before + ZZZ = 4 dropped
        assert!(out.contains("bridge_turn_cost_dropped_total{agent=\"codex\"} 4"));
        assert!(out.contains("bridge_turn_tokens_total{agent=\"codex\",kind=\"input\"} 3"));
        assert!(!out.contains("currency=\"us\""));
        assert!(!out.contains("currency=\"\""));
        assert!(!out.contains("currency=\"dollars\""));
        assert!(!out.contains("currency=\"ZZZ\""));
    }

    #[test]
    fn prometheus_normalizes_unbounded_labels() {
        let observer = PrometheusObserver::new(LabelVocabulary::default()).unwrap();
        let c = ctx(
            "turn-dup",
            "unbounded-user-value",
            Some("custom-model"),
            Some("weird"),
        );
        let ok = TurnOutcome::Success;
        for _ in 0..2 {
            observer.record(&ObsEvent::TurnFinished {
                ctx: &c,
                latency: Duration::from_secs(1),
                ttft: None,
                outcome: &ok,
            });
        }
        let out = observer.endpoint().render().unwrap();
        assert!(out.contains("bridge_turns_total{agent=\"other\",effort=\"other\",model=\"other\",outcome=\"success\"} 2"));
    }

    #[test]
    fn dedup_observer_forwards_turn_finished_to_all_sinks_once() {
        struct RecordingSink {
            count: AtomicUsize,
        }
        impl Observer for RecordingSink {
            fn record(&self, _e: &ObsEvent<'_>) {
                self.count.fetch_add(1, Ordering::SeqCst);
            }
        }

        let first = Arc::new(RecordingSink {
            count: AtomicUsize::new(0),
        });
        let second = Arc::new(RecordingSink {
            count: AtomicUsize::new(0),
        });
        let fanout = FanoutObserver::new(vec![first.clone(), second.clone()]);
        let observer = DedupObserver::new(Arc::new(fanout));
        let c = ctx("turn-dedup-2", "codex", Some("gpt-5.5"), Some("high"));
        let ok = TurnOutcome::Success;

        observer.record(&ObsEvent::TurnFinished {
            ctx: &c,
            latency: Duration::from_secs(1),
            ttft: None,
            outcome: &ok,
        });
        observer.record(&ObsEvent::TurnFinished {
            ctx: &c,
            latency: Duration::from_secs(1),
            ttft: None,
            outcome: &ok,
        });

        assert_eq!(first.count.load(Ordering::SeqCst), 1);
        assert_eq!(second.count.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::subscriber::with_default;
    use tracing_subscriber::fmt::MakeWriter;

    /// A `MakeWriter` that writes into a shared `Vec<u8>`.
    #[derive(Clone)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl BufWriter {
        fn new() -> (Self, Arc<Mutex<Vec<u8>>>) {
            let buf = Arc::new(Mutex::new(Vec::new()));
            (BufWriter(buf.clone()), buf)
        }
    }

    impl<'a> MakeWriter<'a> for BufWriter {
        type Writer = LockedWriter;

        fn make_writer(&'a self) -> Self::Writer {
            LockedWriter(self.0.clone())
        }
    }

    struct LockedWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LockedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn span_carries_all_four_ids() {
        let (writer, buf) = BufWriter::new();

        let subscriber = tracing_subscriber::fmt().with_writer(writer).finish();

        with_default(subscriber, || {
            let span = task_span("t", "s", "c", "kiro");
            let _guard = span.enter();
            tracing::info!("hi");
        });

        let captured = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        for key in ["task_id", "session_id", "caller_id", "agent_id"] {
            assert!(captured.contains(key), "missing {key} in: {captured}");
        }
    }

    #[test]
    fn init_is_idempotent() {
        // Calling init() twice must not panic.
        init();
        init();
    }

    #[test]
    fn init_stderr_is_idempotent() {
        // Calling init_stderr() twice must not panic.
        init_stderr();
        init_stderr();
    }

    /// Emit one event per level through `serve`'s filter for `rust_log`; return the captured JSON.
    fn capture_serve_filtered(rust_log: Option<&str>) -> String {
        let (writer, buf) = BufWriter::new();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(writer)
            .with_env_filter(serve_env_filter(rust_log))
            .finish();
        with_default(subscriber, || {
            tracing::error!("serve-filter-error-sentinel");
            tracing::warn!("serve-filter-warn-sentinel");
            tracing::info!("serve-filter-info-sentinel");
        });
        let captured = buf.lock().unwrap().clone();
        String::from_utf8(captured).unwrap()
    }

    #[test]
    fn serve_filter_defaults_to_warn_when_rust_log_is_unset() {
        use tracing_subscriber::filter::LevelFilter;
        assert_eq!(
            serve_env_filter(None).max_level_hint(),
            Some(LevelFilter::WARN)
        );
        let captured = capture_serve_filtered(None);
        assert!(
            captured.contains("serve-filter-error-sentinel"),
            "{captured}"
        );
        assert!(
            captured.contains("serve-filter-warn-sentinel"),
            "{captured}"
        );
        assert!(
            !captured.contains("serve-filter-info-sentinel"),
            "{captured}"
        );
        // Like `init`'s from_default_env: an empty or wholly invalid value is not a filter.
        for not_a_filter in ["", "a2a_bridge=not-a-level"] {
            assert_eq!(
                serve_env_filter(Some(not_a_filter)).max_level_hint(),
                Some(LevelFilter::WARN),
                "RUST_LOG={not_a_filter:?}"
            );
        }
    }

    #[test]
    fn explicit_rust_log_overrides_the_serve_default_in_both_directions() {
        use tracing_subscriber::filter::LevelFilter;
        assert_eq!(
            serve_env_filter(Some("error")).max_level_hint(),
            Some(LevelFilter::ERROR)
        );
        let quiet = capture_serve_filtered(Some("error"));
        assert!(quiet.contains("serve-filter-error-sentinel"), "{quiet}");
        assert!(!quiet.contains("serve-filter-warn-sentinel"), "{quiet}");

        let verbose = capture_serve_filtered(Some("info"));
        assert!(verbose.contains("serve-filter-info-sentinel"), "{verbose}");
    }

    #[test]
    fn init_serve_is_idempotent() {
        init_serve();
        init_serve();
    }
}

/// Closed workflow metric vocabulary. Unknown configured values collapse to `other`;
/// locator/session/generation identifiers are intentionally absent from this API.
#[derive(Clone, Debug, Default)]
pub struct WorkflowLabelVocabulary {
    pub workflows: HashSet<String>,
    pub task_classes: HashSet<String>,
    pub policies: HashSet<String>,
}
pub struct WorkflowMetricSample<'a> {
    pub workflow: &'a str,
    pub task_class: &'a str,
    pub surface: &'a str,
    pub policy: &'a str,
    pub outcome: &'a str,
    pub telemetry_complete: bool,
    pub work_seconds: f64,
    pub end_to_end_seconds: f64,
}

pub struct WorkflowMetrics {
    registry: Registry,
    vocabulary: WorkflowLabelVocabulary,
    total: CounterVec,
    work_duration: HistogramVec,
    end_to_end_duration: HistogramVec,
    in_flight: prometheus::IntGaugeVec,
    telemetry_unavailable: IntCounterVec,
}
impl WorkflowMetrics {
    pub fn new(vocabulary: WorkflowLabelVocabulary) -> Result<Self, prometheus::Error> {
        Self::new_with_registry(Registry::new(), vocabulary)
    }

    fn new_with_registry(
        registry: Registry,
        vocabulary: WorkflowLabelVocabulary,
    ) -> Result<Self, prometheus::Error> {
        let labels = &["workflow", "task_class", "surface", "policy", "outcome"];
        let total = CounterVec::new(
            Opts::new(
                "bridge_workflows_total",
                "Terminal workflow attempts by bounded dimensions",
            ),
            labels,
        )?;
        let buckets = vec![
            1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1_800.0, 3_600.0, 7_200.0, 14_400.0,
            28_800.0, 43_200.0,
        ];
        let work_duration = HistogramVec::new(
            HistogramOpts::new(
                "bridge_workflow_work_duration_seconds",
                "Workflow monotonic work duration",
            )
            .buckets(buckets.clone()),
            labels,
        )?;
        let end_to_end_duration = HistogramVec::new(
            HistogramOpts::new(
                "bridge_workflow_end_to_end_duration_seconds",
                "Workflow queue through finalization duration",
            )
            .buckets(buckets),
            labels,
        )?;
        let in_flight = prometheus::IntGaugeVec::new(
            Opts::new("bridge_workflows_in_flight", "Current workflow attempts"),
            &["task_class", "surface"],
        )?;
        let telemetry_unavailable = IntCounterVec::new(
            Opts::new(
                "bridge_workflow_telemetry_unavailable_total",
                "Optional history reservation failures",
            ),
            &["reason"],
        )?;
        for collector in [
            Box::new(total.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(work_duration.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(end_to_end_duration.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(in_flight.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(telemetry_unavailable.clone()) as Box<dyn prometheus::core::Collector>,
        ] {
            registry.register(collector)?;
        }
        Ok(Self {
            registry,
            vocabulary,
            total,
            work_duration,
            end_to_end_duration,
            in_flight,
            telemetry_unavailable,
        })
    }
    fn norm(set: &HashSet<String>, value: &str) -> String {
        if set.contains(value) {
            value.to_string()
        } else {
            "other".to_string()
        }
    }
    fn surface(value: &str) -> &'static str {
        match value {
            "offline" => "offline",
            "served_task" => "served_task",
            "direct_unary" => "direct_unary",
            "mcp" => "mcp",
            _ => "other",
        }
    }
    fn outcome(value: &str) -> &'static str {
        match value {
            "completed" => "completed",
            "failed" => "failed",
            "canceled" => "canceled",
            "interrupted" => "interrupted",
            _ => "other",
        }
    }
    pub fn record_terminal(&self, sample: &WorkflowMetricSample<'_>) {
        let workflow = Self::norm(&self.vocabulary.workflows, sample.workflow);
        let task_class = Self::norm(&self.vocabulary.task_classes, sample.task_class);
        let policy = Self::norm(&self.vocabulary.policies, sample.policy);
        let labels = [
            &*workflow,
            &*task_class,
            Self::surface(sample.surface),
            &*policy,
            Self::outcome(sample.outcome),
        ];
        self.total.with_label_values(&labels).inc();
        if sample.telemetry_complete {
            self.work_duration
                .with_label_values(&labels)
                .observe(sample.work_seconds);
            self.end_to_end_duration
                .with_label_values(&labels)
                .observe(sample.end_to_end_seconds);
        }
    }
    pub fn set_in_flight(&self, task_class: &str, surface: &str, delta: i64) {
        let task_class = Self::norm(&self.vocabulary.task_classes, task_class);
        let gauge = self
            .in_flight
            .with_label_values(&[&task_class, Self::surface(surface)]);
        if delta >= 0 {
            gauge.add(delta);
        } else {
            gauge.sub(delta.saturating_abs());
        }
    }
    pub fn record_telemetry_unavailable(
        &self,
        reason: bridge_core::workflow_history::LedgerUnavailableReason,
    ) {
        self.telemetry_unavailable
            .with_label_values(&[reason.as_str()])
            .inc();
    }
    pub fn endpoint(&self) -> MetricsEndpoint {
        MetricsEndpoint {
            registry: self.registry.clone(),
        }
    }
}

#[cfg(test)]
mod r2f0a_workflow_metric_tests {
    use super::*;

    #[test]
    fn workflow_metrics_have_multi_hour_buckets_and_no_identity_labels() {
        let metrics = WorkflowMetrics::new(WorkflowLabelVocabulary {
            workflows: HashSet::from(["code-review".into()]),
            task_classes: HashSet::from(["review".into()]),
            policies: HashSet::from(["r2f0a".into()]),
        })
        .unwrap();
        metrics.record_terminal(&WorkflowMetricSample {
            workflow: "unknown-configured-workflow",
            task_class: "review",
            surface: "offline",
            policy: "r2f0a",
            outcome: "completed",
            telemetry_complete: true,
            work_seconds: 8_000.0,
            end_to_end_seconds: 43_200.0,
        });
        let text = metrics.endpoint().render().unwrap();
        assert!(text.contains("bridge_workflow_work_duration_seconds_bucket"));
        assert!(text.contains("le=\"43200\""));
        assert!(text.contains("workflow=\"other\""));
        for forbidden in [
            "execution_id",
            "attempt_id",
            "task_id",
            "session_id",
            "generation_id",
            "workload_fingerprint",
        ] {
            assert!(!text.contains(forbidden), "{forbidden} must not be a label");
        }
    }

    #[test]
    fn stopped_attempt_balances_in_flight_without_fabricating_terminal_metrics() {
        let observer = PrometheusObserver::new_with_workflow_vocabulary(
            LabelVocabulary::default(),
            WorkflowLabelVocabulary {
                workflows: HashSet::from(["code-review".into()]),
                task_classes: HashSet::from(["review".into()]),
                policies: HashSet::from(["r2f0a".into()]),
            },
        )
        .unwrap();
        observer.record_workflow(&WorkflowObsEvent::Started {
            task_class: "review",
            surface: "served_task",
        });
        observer.record_workflow(&WorkflowObsEvent::Stopped {
            task_class: "review",
            surface: "served_task",
        });

        let text = observer.endpoint().render().unwrap();
        let gauge = text
            .lines()
            .find(|line| {
                line.starts_with("bridge_workflows_in_flight{")
                    && line.contains("task_class=\"review\"")
                    && line.contains("surface=\"served_task\"")
            })
            .expect("in-flight series exists");
        assert!(gauge.ends_with(" 0"), "{gauge}");
        assert!(!text
            .lines()
            .any(|line| line.starts_with("bridge_workflows_total{")));
    }
    fn completed_attempt(
        identity: bridge_core::ids::AttemptIdentity,
    ) -> bridge_core::workflow_history::CompletedAttempt {
        bridge_core::workflow_history::CompletedAttempt {
            reservation: bridge_core::workflow_history::AttemptReservation {
                identity,
                task_id: None,
                workflow: "code-review".into(),
                task_class: "review".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::Offline,
                policy: "r2f0a".into(),
                workload_fingerprint: "shape-a".into(),
                started_ms: 1_000,
                workload_fingerprint_complete: true,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            },
            terminal: bridge_core::workflow_history::AttemptTerminal {
                completed_ms: 2_000,
                work_ms: 700,
                end_to_end_ms: 1_000,
                queue_ms: 0,
                cancellation_ms: 0,
                cleanup_ms: 0,
                finalization_ms: 300,
                outcome: "completed".into(),
                terminal_reason: "completed".into(),
                producer_terminal: "unknown".into(),
                final_message: "unknown".into(),
                process_liveness: "unknown".into(),
                terminal_evidence_capability: "unsupported".into(),
                terminal_evidence_version: "none".into(),
                terminal_evidence_source: "none".into(),
                terminal_evidence_complete: false,
                terminal_evidence_counts: Default::default(),
                degraded: false,
                prompt_acceptance: "not_dispatched".into(),
                cleanup_disposition: "complete".into(),
                node_counts: bridge_core::workflow_history::NodeCounts {
                    completed: 1,
                    ..bridge_core::workflow_history::NodeCounts::default()
                },
                policy_trigger_json: None,
                phase_durations: Vec::new(),
                telemetry_complete: true,
                monotonic_clock: true,
            },
        }
    }

    fn workflow_total(text: &str) -> f64 {
        text.lines()
            .find(|line| {
                line.starts_with("bridge_workflows_total{")
                    && line.contains("workflow=\"code-review\"")
                    && line.contains("outcome=\"completed\"")
            })
            .and_then(|line| line.rsplit_once(' '))
            .and_then(|(_, value)| value.parse().ok())
            .expect("completed workflow total exists")
    }

    #[test]
    fn workflow_history_rebuild_and_live_finish_dedupe_by_attempt() {
        let observer = PrometheusObserver::new_with_workflow_vocabulary(
            LabelVocabulary::default(),
            WorkflowLabelVocabulary {
                workflows: HashSet::from(["code-review".into()]),
                task_classes: HashSet::from(["review".into()]),
                policies: HashSet::from(["r2f0a".into()]),
            },
        )
        .unwrap();
        let first = completed_attempt(bridge_core::ids::AttemptIdentity::initial().unwrap());

        observer.rebuild_from_workflow_history(std::slice::from_ref(&first));
        observer.rebuild_from_workflow_history(std::slice::from_ref(&first));
        assert_eq!(workflow_total(&observer.endpoint().render().unwrap()), 1.0);

        observer.record_workflow(&WorkflowObsEvent::Started {
            task_class: "review",
            surface: "offline",
        });
        observer.record_workflow(&WorkflowObsEvent::Finished {
            attempt_id: &first.reservation.identity.attempt_id,
            workflow: "code-review",
            task_class: "review",
            surface: "offline",
            policy: "r2f0a",
            outcome: "completed",
            telemetry_complete: true,
            work_seconds: 0.7,
            end_to_end_seconds: 1.0,
        });
        assert_eq!(workflow_total(&observer.endpoint().render().unwrap()), 1.0);

        let second = completed_attempt(bridge_core::ids::AttemptIdentity::initial().unwrap());
        observer.record_workflow(&WorkflowObsEvent::Started {
            task_class: "review",
            surface: "offline",
        });
        observer.record_workflow(&WorkflowObsEvent::Finished {
            attempt_id: &second.reservation.identity.attempt_id,
            workflow: "code-review",
            task_class: "review",
            surface: "offline",
            policy: "r2f0a",
            outcome: "completed",
            telemetry_complete: true,
            work_seconds: 0.7,
            end_to_end_seconds: 1.0,
        });
        assert_eq!(workflow_total(&observer.endpoint().render().unwrap()), 2.0);
    }

    #[test]
    fn legacy_and_new_incomplete_timing_is_not_observed_live_or_rebuilt() {
        let observer = PrometheusObserver::new_with_workflow_vocabulary(
            LabelVocabulary::default(),
            WorkflowLabelVocabulary {
                workflows: HashSet::from(["code-review".into()]),
                task_classes: HashSet::from(["review".into()]),
                policies: HashSet::from(["r2f0a".into()]),
            },
        )
        .unwrap();
        let mut rebuilt = completed_attempt(bridge_core::ids::AttemptIdentity::initial().unwrap());
        rebuilt.reservation.surface = bridge_core::workflow_history::ExecutionSurface::DirectUnary;
        rebuilt.terminal.work_ms = rebuilt.terminal.end_to_end_ms;
        rebuilt.terminal.finalization_ms = 0;
        rebuilt.terminal.phase_durations = vec![bridge_core::workflow_history::PhaseDuration {
            phase: "work".into(),
            duration_ms: rebuilt.terminal.work_ms,
        }];

        observer.rebuild_from_workflow_history(std::slice::from_ref(&rebuilt));

        let live = bridge_core::ids::AttemptIdentity::initial().unwrap();
        observer.record_workflow(&WorkflowObsEvent::Started {
            task_class: "review",
            surface: "direct_unary",
        });
        observer.record_workflow(&WorkflowObsEvent::Finished {
            attempt_id: &live.attempt_id,
            workflow: "code-review",
            task_class: "review",
            surface: "direct_unary",
            policy: "r2f0a",
            outcome: "completed",
            telemetry_complete: false,
            work_seconds: 0.0,
            end_to_end_seconds: 0.0,
        });

        let text = observer.endpoint().render().unwrap();
        assert_eq!(workflow_total(&text), 2.0);
        for metric in [
            "bridge_workflow_work_duration_seconds",
            "bridge_workflow_end_to_end_duration_seconds",
        ] {
            assert!(
                !text
                    .lines()
                    .any(|line| line.starts_with(metric)
                        && line.contains("surface=\"direct_unary\"")),
                "incomplete timing must not create a duration series: {text}"
            );
        }
    }
}
