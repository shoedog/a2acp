use super::*;
use bridge_core::attestation::{NoAttestationV1, RejectedAttestation};
use bridge_core::diagnostics::{
    DiagnosticFailureClass, DiagnosticPhase, FailureDisposition, InMemoryDiagnosticObserver,
    PhaseStatus,
};
use bridge_core::domain::EffectiveConfig;
use bridge_core::error::BridgeError;
use bridge_core::ports::{AgentBackend, BackendObservers, RichEventSink, Update};
use bridge_core::process::OwnedProcessTreeV1;
use bridge_core::reaper::{ContainerStartProbeFn, ReapAttemptFn, ReapFailure};
use bridge_core::SessionCwd;
use futures::StreamExt;
use std::time::Duration;

// ── SDK connection path (transport-generic, in-process fake agent) ──────────

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, AuthMethodAgent, AuthMethodId, InitializeRequest,
    InitializeResponse, SessionCapabilities, SessionCloseCapabilities, SessionListCapabilities,
    SessionResumeCapabilities,
};
use agent_client_protocol::{Agent, Channel};

fn trace_source_violations(source: &str) -> Vec<String> {
    trace_source_violations_with_funnel(source, true)
}

fn trace_source_violations_with_funnel(source: &str, allow_typed_funnel: bool) -> Vec<String> {
    use syn::visit::Visit;

    struct Visitor {
        allow_typed_funnel: bool,
        module_depth: usize,
        inside_trace_impl: bool,
        inside_emit: bool,
        violations: Vec<String>,
    }

    fn use_tree_contains_tracing(tree: &syn::UseTree) -> bool {
        match tree {
            syn::UseTree::Path(path) => {
                path.ident == "tracing" || use_tree_contains_tracing(&path.tree)
            }
            syn::UseTree::Name(name) => name.ident == "tracing",
            syn::UseTree::Rename(rename) => rename.ident == "tracing" || rename.rename == "tracing",
            syn::UseTree::Group(group) => group.items.iter().any(use_tree_contains_tracing),
            syn::UseTree::Glob(_) => false,
        }
    }

    fn is_test_only_module(node: &syn::ItemMod) -> bool {
        node.attrs.iter().any(|attribute| match &attribute.meta {
            syn::Meta::List(list) if list.path.is_ident("cfg") => list.tokens.to_string() == "test",
            _ => false,
        })
    }

    fn item_macro_contains_ident(node: &syn::ItemMacro, expected: &str) -> bool {
        node.mac
            .tokens
            .to_string()
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|token| token == expected)
    }

    impl<'ast> Visit<'ast> for Visitor {
        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            if is_test_only_module(node) {
                return;
            }
            let prior = self.module_depth;
            self.module_depth += 1;
            syn::visit::visit_item_mod(self, node);
            self.module_depth = prior;
        }

        fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
            let is_funnel = self.allow_typed_funnel
                && self.module_depth == 0
                && node.trait_.is_none()
                && match node.self_ty.as_ref() {
                    syn::Type::Path(path) => {
                        path.qself.is_none()
                            && path.path.segments.len() == 1
                            && path.path.is_ident("AcpTraceEvent")
                    }
                    _ => false,
                };
            let prior = self.inside_trace_impl;
            self.inside_trace_impl = is_funnel;
            syn::visit::visit_item_impl(self, node);
            self.inside_trace_impl = prior;
        }

        fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
            let prior = self.inside_emit;
            let exact_receiver = matches!(
                node.sig.inputs.first(),
                Some(syn::FnArg::Receiver(receiver))
                    if receiver.reference.is_none()
                        && receiver.mutability.is_none()
                        && receiver.colon_token.is_none()
            );
            self.inside_emit = self.inside_trace_impl
                && node.sig.ident == "emit"
                && node.sig.inputs.len() == 1
                && exact_receiver
                && node.sig.generics.params.is_empty()
                && node.sig.asyncness.is_none()
                && node.sig.unsafety.is_none()
                && node.sig.abi.is_none()
                && node.sig.variadic.is_none()
                && matches!(node.sig.output, syn::ReturnType::Default);
            syn::visit::visit_impl_item_fn(self, node);
            self.inside_emit = prior;
        }

        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            if node
                .path
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "tracing")
            {
                self.violations
                    .push("direct tracing expression bypasses the typed funnel".to_string());
            }
            syn::visit::visit_expr_path(self, node);
        }

        fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
            if node
                .path
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "tracing")
            {
                self.violations
                    .push("direct tracing type bypasses the typed funnel".to_string());
            }
            syn::visit::visit_type_path(self, node);
        }

        fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
            if use_tree_contains_tracing(&node.tree) {
                self.violations
                    .push("tracing import or alias bypasses the typed funnel".to_string());
            }
            syn::visit::visit_item_use(self, node);
        }

        fn visit_item_extern_crate(&mut self, node: &'ast syn::ItemExternCrate) {
            if node.ident == "tracing" {
                self.violations
                    .push("tracing extern-crate alias bypasses the typed funnel".to_string());
            }
            syn::visit::visit_item_extern_crate(self, node);
        }

        fn visit_attribute(&mut self, node: &'ast syn::Attribute) {
            let segments: Vec<String> = node
                .path()
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            if segments.first().is_some_and(|name| name == "tracing")
                || segments.last().is_some_and(|name| name == "instrument")
            {
                self.violations
                    .push("tracing attribute bypasses the typed funnel".to_string());
            }
            syn::visit::visit_attribute(self, node);
        }

        fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
            if node.ident.is_some() && item_macro_contains_ident(node, "tracing") {
                self.violations
                    .push("local macro expansion bypasses the typed trace funnel".to_string());
            }
            syn::visit::visit_item_macro(self, node);
        }

        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            let segments: Vec<String> = node
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            let is_log_macro = segments.last().is_some_and(|name| {
                matches!(name.as_str(), "trace" | "debug" | "info" | "warn" | "error")
            });
            let is_trace_macro = segments.last().is_some_and(|name| {
                matches!(
                    name.as_str(),
                    "trace"
                        | "debug"
                        | "info"
                        | "warn"
                        | "error"
                        | "event"
                        | "span"
                        | "trace_span"
                        | "debug_span"
                        | "info_span"
                        | "warn_span"
                        | "error_span"
                        | "enabled"
                )
            });
            let direct_tracing_macro = segments.first().is_some_and(|name| name == "tracing");
            let exact_funnel_call =
                self.inside_emit && segments.len() == 2 && segments[0] == "tracing" && is_log_macro;
            if (direct_tracing_macro || is_trace_macro || self.inside_trace_impl)
                && !exact_funnel_call
            {
                self.violations
                    .push("trace macro bypasses AcpTraceEvent::emit".to_string());
            }
            syn::visit::visit_macro(self, node);
        }
    }

    let syntax = syn::parse_file(source).unwrap();
    let mut visitor = Visitor {
        allow_typed_funnel,
        module_depth: 0,
        inside_trace_impl: false,
        inside_emit: false,
        violations: Vec::new(),
    };
    visitor.visit_file(&syntax);
    visitor.violations
}

#[test]
fn trace_source_guard_rejects_direct_calls_outside_typed_funnel() {
    fn collect_prod_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_prod_rs(&path, out);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs")
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("_tests.rs"))
            {
                out.push(path);
            }
        }
    }
    let source = include_str!("acp_backend.rs");
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_prod_rs(&src, &mut files);
    files.sort();
    let funnel_root = src.join("acp_backend.rs");
    assert!(
        files.contains(&src.join("acp_backend/agent_backend_impl.rs")),
        "trace source guard must recurse into src/acp_backend/ submodules"
    );
    let mut violations = Vec::new();
    for path in files {
        let file = std::fs::read_to_string(&path).unwrap();
        let allow_typed_funnel = path == funnel_root;
        violations.extend(
            trace_source_violations_with_funnel(&file, allow_typed_funnel)
                .into_iter()
                .map(|violation| format!("{}: {violation}", path.display())),
        );
    }
    assert!(
        violations.is_empty(),
        "production trace calls bypassed the typed funnel: {violations:?}"
    );
    assert!(
        !trace_source_violations("fn leak(secret: &str) { tracing::warn!(%secret); }").is_empty()
    );
    assert!(!trace_source_violations(
        "use tracing::warn; fn leak(secret: &str) { warn!(%secret); }"
    )
    .is_empty());
    assert!(!trace_source_violations(
        "use tracing as t; fn leak(secret: &str) { t::warn!(%secret); }"
    )
    .is_empty());
    assert!(!trace_source_violations(
            "enum AcpTraceEvent { Safe } impl AcpTraceEvent { fn helper(self) { tracing::warn!(\"leak\"); } }"
        )
        .is_empty());
    assert!(!trace_source_violations(
        "enum AcpTraceEvent { Safe } impl AcpTraceEvent { fn emit(self) { leak!(self); } }"
    )
    .is_empty());
    assert!(!trace_source_violations(
        "fn leak(secret: &str) { tracing::Span::current().record(\"secret\", secret); }"
    )
    .is_empty());
    assert!(!trace_source_violations(
            "trait Leak { fn emit(self, secret: &str); } enum AcpTraceEvent { Safe } \
             impl Leak for AcpTraceEvent { fn emit(self, secret: &str) { tracing::warn!(%secret); } }"
        )
        .is_empty());
    assert!(!trace_source_violations(
        "#[tracing::instrument] fn leak(secret: &str) { let _ = secret; }"
    )
    .is_empty());
    assert!(!trace_source_violations(
        "macro_rules! leak { ($secret:expr) => { tracing::warn!(%$secret); } } \
             fn expose(secret: &str) { leak!(secret); }"
    )
    .is_empty());
    assert!(!trace_source_violations(
        "mod nested { enum AcpTraceEvent { Leak(String) } \
             impl AcpTraceEvent { fn emit(self) { tracing::warn!(\"leak\"); } } }"
    )
    .is_empty());
    assert!(
        !trace_source_violations_with_funnel(
            "enum AcpTraceEvent { Leak } \
                 impl AcpTraceEvent { fn emit(self) { tracing::warn!(\"sibling leak\"); } }",
            false,
        )
        .is_empty(),
        "a root-level lookalike in a sibling source file must not become the trusted funnel"
    );
    assert!(!trace_source_violations(
        "extern crate tracing as telemetry; \
             macro_rules! leak { () => { telemetry::warn!(\"leak\"); } } fn expose() { leak!(); }"
    )
    .is_empty());
    assert!(trace_source_violations(
        "#[cfg(test)] mod tests { fn capture() { tracing::subscriber::with_default((), || {}); } }"
    )
    .is_empty());

    let syntax = syn::parse_file(source).unwrap();
    let event = syntax
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Enum(item) if item.ident == "AcpTraceEvent" => Some(item),
            _ => None,
        })
        .expect("typed trace event enum");
    for field in event.variants.iter().flat_map(|variant| &variant.fields) {
        let syn::Type::Path(path) = &field.ty else {
            panic!("trace funnel accepts a non-scalar field");
        };
        let name = path.path.segments.last().unwrap().ident.to_string();
        assert!(
            matches!(name.as_str(), "bool" | "u16" | "i64"),
            "trace funnel must not accept opaque runtime data: {name}"
        );
    }
}

#[derive(Clone)]
struct TraceCapture(Arc<StdMutex<Vec<u8>>>);

struct TraceWriter(Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TraceCapture {
    type Writer = TraceWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TraceWriter(self.0.clone())
    }
}

fn action_result(disposition: ResourceActionDispositionV1) -> ResourceActionResultV1 {
    ResourceActionResultV1 {
        disposition,
        duration_ms: 0,
        recovery_owner: None,
        cause: None,
    }
}

#[test]
fn every_non_success_process_disposition_refuses_acp_teardown() {
    for disposition in [
        ResourceActionDispositionV1::Failed,
        ResourceActionDispositionV1::Partial,
        ResourceActionDispositionV1::Unknown,
    ] {
        let result: Result<ResourceActionResultV1, ()> = Ok(action_result(disposition.clone()));
        assert!(process_action_failed(&result), "{disposition:?}");
        assert!(optional_process_action_failed(&Ok::<_, ()>(Some(
            action_result(disposition)
        ))));
    }
    for disposition in [
        ResourceActionDispositionV1::Complete,
        ResourceActionDispositionV1::NotNeeded,
    ] {
        let result: Result<ResourceActionResultV1, ()> = Ok(action_result(disposition.clone()));
        assert!(!process_action_failed(&result), "{disposition:?}");
    }
}

#[test]
fn unpublished_process_consumers_emit_refusal_for_failed_disposition() {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);
    let failed: Result<ResourceActionResultV1, ()> =
        Ok(action_result(ResourceActionDispositionV1::Failed));

    assert!(record_unpublished_blocking_process_action(&failed));
    assert!(record_unpublished_async_process_action(&failed));

    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(output.contains("acp.process_flight_unpublished_blocking_refused"));
    assert!(output.contains("acp.process_flight_unpublished_async_refused"));
}

#[test]
fn backend_drop_consumer_emits_refusal_for_failed_disposition() {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);
    let failed: Result<Option<ResourceActionResultV1>, ()> =
        Ok(Some(action_result(ResourceActionDispositionV1::Failed)));

    assert!(record_backend_final_drop_process_action(&failed));

    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(output.contains("acp.process_flight_backend_drop_refused"));
}

#[test]
fn all_teardown_consumer_sites_use_the_tested_loud_handlers() {
    let parent = include_str!("acp_backend.rs")
        .split("// ── Tests")
        .next()
        .unwrap();
    let agent_backend_impl = include_str!("acp_backend/agent_backend_impl.rs");
    let production = [
        parent,
        include_str!("acp_backend/protocol.rs"),
        include_str!("acp_backend/turn_watch.rs"),
        include_str!("acp_backend/session_state.rs"),
        agent_backend_impl,
    ]
    .join("\n");
    assert_eq!(
        production
            .matches("record_unpublished_blocking_process_action(&termination);")
            .count(),
        3,
        "the cleanup worker and both blocking Drop branches stay disposition-aware"
    );
    assert_eq!(
        production
            .matches("record_unpublished_async_process_action(&termination);")
            .count(),
        2,
        "both async unpublished-process branches stay disposition-aware"
    );
    assert_eq!(
        production
            .matches("record_backend_final_drop_process_action(&final_drop);")
            .count(),
        1,
        "backend final Drop stays disposition-aware"
    );
    assert_eq!(
        agent_backend_impl
            .matches("process_action_failed(&termination)")
            .count(),
        1,
        "AgentBackend::retire stays disposition-aware across submodule extraction"
    );
}

#[test]
fn typed_trace_funnel_emits_metadata_without_opaque_secret_text() {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let known_secret = "sk-known-secret-must-not-appear";
    tracing::dispatcher::with_default(&dispatch, || {
        for event in [
            AcpTraceEvent::ModelOptionsMissing,
            AcpTraceEvent::EffortBelowMinimum {
                advertised_count: AcpTraceEvent::bounded_count(known_secret.len()),
            },
            AcpTraceEvent::EffortOptionMissing,
            AcpTraceEvent::MintEffortDropped {
                advertised_count: AcpTraceEvent::bounded_count(known_secret.len()),
            },
            AcpTraceEvent::ConfigResolved {
                effort_applied: true,
                fell_back: false,
            },
            AcpTraceEvent::EffortFallback,
            AcpTraceEvent::EffortRequestRejected { rpc_code: -32603 },
            AcpTraceEvent::EffortWalkdownExhausted { rpc_code: -32602 },
            AcpTraceEvent::EffortWalkdownRetry { rpc_code: -32601 },
            AcpTraceEvent::InitializeFailed,
            AcpTraceEvent::AuthMethodMismatch {
                advertised_count: AcpTraceEvent::bounded_count(known_secret.len()),
            },
            AcpTraceEvent::PreAuthenticated {
                advertised_count: AcpTraceEvent::bounded_count(known_secret.len()),
            },
            AcpTraceEvent::SessionCreateFailed,
            AcpTraceEvent::DiscoverySessionCreateFailed,
            AcpTraceEvent::PromptFailed,
            AcpTraceEvent::WarmConfigNotAdvertised,
            AcpTraceEvent::WarmConfigRejected,
            AcpTraceEvent::SessionCloseAcknowledged {
                owner_key_fingerprint: AcpTraceEvent::owner_key_fingerprint(known_secret),
            },
            AcpTraceEvent::SessionCloseRejected {
                owner_key_fingerprint: AcpTraceEvent::owner_key_fingerprint(known_secret),
                rpc_code: -32603,
            },
            AcpTraceEvent::SessionCloseUnanswered {
                owner_key_fingerprint: AcpTraceEvent::owner_key_fingerprint(known_secret),
            },
            AcpTraceEvent::SessionCloseAbandoned {
                owner_key_fingerprint: AcpTraceEvent::owner_key_fingerprint(known_secret),
                sent: true,
                connection_unavailable: true,
            },
        ] {
            event.emit();
        }
    });
    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(output.contains("acp.prompt_failed"));
    assert!(!output.contains(known_secret));
    assert!(!output.contains("sk-known-secret"));
}

struct RejectOnRecord {
    count: AtomicU64,
    reject_at: u64,
}

#[async_trait::async_trait]
impl DiagnosticObserver for RejectOnRecord {
    async fn record(
        &self,
        _event: bridge_core::diagnostics::DiagnosticEvent,
    ) -> Result<(), BridgeError> {
        let current = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if current == self.reject_at {
            Err(BridgeError::StoreFailure)
        } else {
            Ok(())
        }
    }
}

struct BlockOnRecord {
    count: AtomicU64,
    block_at: u64,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl DiagnosticObserver for BlockOnRecord {
    async fn record(
        &self,
        _event: bridge_core::diagnostics::DiagnosticEvent,
    ) -> Result<(), BridgeError> {
        let current = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if current == self.block_at {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

#[test]
fn bump_activity_advances_last_activity() {
    let w = TurnWatch::new(resolve_turn_liveness_v1(&Default::default(), None));
    std::thread::sleep(std::time::Duration::from_millis(2));
    bump_activity(&w);
    assert!(
        w.last_activity_ms
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
}

#[test]
fn dispatch_install_and_fence_close_share_one_atomic_gate() {
    let dispatch_gate = Arc::new(StdMutex::new(()));
    let unavailable = Arc::new(AtomicBool::new(false));
    let accepted = Arc::new(AtomicBool::new(false));
    let install_entered = Arc::new(std::sync::Barrier::new(2));
    let release_install = Arc::new(std::sync::Barrier::new(2));
    let (installed_tx, installed_rx) = std::sync::mpsc::channel();
    let install_thread = {
        let dispatch_gate = Arc::clone(&dispatch_gate);
        let unavailable = Arc::clone(&unavailable);
        let accepted = Arc::clone(&accepted);
        let install_entered = Arc::clone(&install_entered);
        let release_install = Arc::clone(&release_install);
        std::thread::spawn(move || {
            let installed =
                AcpBackend::install_prompt_request(&dispatch_gate, &unavailable, &accepted, || {
                    install_entered.wait();
                    release_install.wait();
                    "installed"
                });
            installed_tx.send(installed).unwrap();
        })
    };
    install_entered.wait();
    assert!(
        dispatch_gate.try_lock().is_err(),
        "request installation must hold the connection-wide gate"
    );
    assert!(
        !accepted.load(Ordering::SeqCst),
        "a published route must remain pre-acceptance while installation is incomplete"
    );

    let close_started = Arc::new(std::sync::Barrier::new(2));
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let close_thread = {
        let dispatch_gate = Arc::clone(&dispatch_gate);
        let unavailable = Arc::clone(&unavailable);
        let close_started = Arc::clone(&close_started);
        std::thread::spawn(move || {
            close_started.wait();
            AcpBackend::close_connection_fence(&dispatch_gate, &unavailable);
            closed_tx.send(()).unwrap();
        })
    };
    close_started.wait();
    assert!(
        closed_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "fence close must wait until request installation leaves the same gate"
    );

    release_install.wait();
    assert_eq!(installed_rx.recv().unwrap(), Some("installed"));
    assert!(
        accepted.load(Ordering::SeqCst),
        "installation must cross the accepted-work barrier before releasing the gate"
    );
    closed_rx.recv().unwrap();
    install_thread.join().unwrap();
    close_thread.join().unwrap();
    assert!(unavailable.load(Ordering::SeqCst));
}

#[test]
fn cancel_delivery_fence_orders_acceptance_sample() {
    let dispatch_gate = Arc::new(StdMutex::new(()));
    let unavailable = Arc::new(AtomicBool::new(false));
    let accepted = Arc::new(AtomicBool::new(false));
    let install_entered = Arc::new(std::sync::Barrier::new(2));
    let release_install = Arc::new(std::sync::Barrier::new(2));
    let install_thread = {
        let dispatch_gate = Arc::clone(&dispatch_gate);
        let unavailable = Arc::clone(&unavailable);
        let accepted = Arc::clone(&accepted);
        let install_entered = Arc::clone(&install_entered);
        let release_install = Arc::clone(&release_install);
        std::thread::spawn(move || {
            AcpBackend::install_prompt_request(&dispatch_gate, &unavailable, &accepted, || {
                install_entered.wait();
                release_install.wait();
                "installed"
            })
        })
    };
    install_entered.wait();
    let (failure_tx, failure_rx) = std::sync::mpsc::channel();
    let failure_thread = {
        let dispatch_gate = Arc::clone(&dispatch_gate);
        let unavailable = Arc::clone(&unavailable);
        let accepted = Arc::clone(&accepted);
        std::thread::spawn(move || {
            let failure = AcpBackend::send_cancel_under_dispatch_fence(
                &dispatch_gate,
                &unavailable,
                || Some(accepted),
                || Err::<(), _>("closed"),
            )
            .unwrap_err();
            failure_tx.send(failure).unwrap();
        })
    };
    assert!(
        failure_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "cancel failure must wait for in-gate request installation"
    );
    release_install.wait();
    assert_eq!(install_thread.join().unwrap(), Some("installed"));
    let failure = failure_rx.recv().unwrap();
    failure_thread.join().unwrap();
    assert!(failure.prompt_may_have_been_accepted);
    assert!(unavailable.load(Ordering::SeqCst));

    let pre_gate = Arc::new(StdMutex::new(()));
    let pre_unavailable = Arc::new(AtomicBool::new(false));
    let pre_accepted = Arc::new(AtomicBool::new(false));
    let send_entered = Arc::new(std::sync::Barrier::new(2));
    let release_send = Arc::new(std::sync::Barrier::new(2));
    let (pre_failure_tx, pre_failure_rx) = std::sync::mpsc::channel();
    let pre_failure_thread = {
        let pre_gate = Arc::clone(&pre_gate);
        let pre_unavailable = Arc::clone(&pre_unavailable);
        let send_entered = Arc::clone(&send_entered);
        let release_send = Arc::clone(&release_send);
        std::thread::spawn(move || {
            let failure = AcpBackend::send_cancel_under_dispatch_fence(
                &pre_gate,
                &pre_unavailable,
                || None,
                || {
                    send_entered.wait();
                    release_send.wait();
                    Err::<(), _>("closed")
                },
            )
            .unwrap_err();
            pre_failure_tx.send(failure).unwrap();
        })
    };
    send_entered.wait();
    let (pre_install_tx, pre_install_rx) = std::sync::mpsc::channel();
    let pre_install_thread = {
        let pre_gate = Arc::clone(&pre_gate);
        let pre_unavailable = Arc::clone(&pre_unavailable);
        let pre_accepted = Arc::clone(&pre_accepted);
        std::thread::spawn(move || {
            let installed = AcpBackend::install_prompt_request(
                &pre_gate,
                &pre_unavailable,
                &pre_accepted,
                || "must not install",
            );
            pre_install_tx.send(installed).unwrap();
        })
    };
    assert!(
        pre_install_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err(),
        "prompt installation must wait while cancel delivery owns the dispatch gate"
    );
    release_send.wait();
    let failure = pre_failure_rx.recv().unwrap();
    assert!(!failure.prompt_may_have_been_accepted);
    assert_eq!(pre_install_rx.recv().unwrap(), None);
    pre_failure_thread.join().unwrap();
    pre_install_thread.join().unwrap();
    assert!(pre_unavailable.load(Ordering::SeqCst));
    assert!(!pre_accepted.load(Ordering::SeqCst));
}

#[test]
fn turn_acceptance_is_operation_scoped_and_distinct_from_route_liveness() {
    let entry = AgentSession::new();
    let accepted = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicBool::new(true));
    let guard =
        TurnAcceptanceGuard::install(Arc::clone(&entry.turn_accepted), Arc::clone(&accepted));

    assert!(active.load(Ordering::SeqCst));
    assert!(!AcpBackend::turn_prompt_accepted(&entry));
    accepted.store(true, Ordering::SeqCst);
    active.store(false, Ordering::SeqCst);
    assert!(
        AcpBackend::turn_prompt_accepted(&entry),
        "acceptance evidence must survive after active routing ends"
    );
    drop(guard);
    assert!(
        AcpBackend::turn_prompt_accepted_handle(&entry).is_none(),
        "operation-scoped acceptance must clear when the turn owner exits"
    );
}

#[tokio::test]
async fn cancellation_settle_prefers_ready_sdk_result_over_ready_local_bounds() {
    // All three arms are ready on the first poll. Without `biased` prompt
    // priority, repeated selection eventually chooses kill/grace and loses
    // the deeper SDK cause.
    for _ in 0..64 {
        let prompt = std::future::ready(Err::<(), _>("deep-sdk-cause"));
        tokio::pin!(prompt);
        let kill = Notify::new();
        kill.notify_one();
        match settle_prompt_after_cancel(prompt.as_mut(), &kill, Duration::ZERO).await {
            CancelSettle::Prompt(Err(cause)) => assert_eq!(cause, "deep-sdk-cause"),
            _ => panic!("a ready SDK terminal must win same-poll local bounds"),
        }
    }
}

/// Spawn an in-process fake ACP agent on `channel` that answers `initialize`
/// with the given response. Returns immediately; the agent loop runs in a task.
fn spawn_fake_agent(channel: Channel, resp: InitializeResponse) {
    tokio::spawn(async move {
        let _ = Agent
            .v1()
            .name("fake-agent")
            .on_receive_request(
                move |_req: InitializeRequest,
                      responder: agent_client_protocol::v1::Responder<InitializeResponse>,
                      _cx| {
                    let resp = resp.clone();
                    async move {
                        responder.respond(resp)?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            // An agent that advertises an auth method must answer `authenticate`
            // (the backend attempts it post-initialize); accept it.
            .on_receive_request(
                move |_req: agent_client_protocol::v1::schema::AuthenticateRequest,
                      responder: agent_client_protocol::v1::Responder<
                    agent_client_protocol::v1::schema::AuthenticateResponse,
                >,
                      _cx| async move {
                    responder
                        .respond(agent_client_protocol::v1::schema::AuthenticateResponse::new())?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(channel)
            .await;
    });
}

/// Spawn an in-process fake ACP agent that *opens* the channel (so it does
/// not EOF) but **never** answers `initialize`: the handler parks forever
/// holding the responder, simulating a hung agent rather than a closed one.
fn spawn_hung_agent(channel: Channel) {
    tokio::spawn(async move {
        let _ = Agent
            .v1()
            .name("hung-agent")
            .on_receive_request(
                move |_req: InitializeRequest,
                      responder: agent_client_protocol::v1::Responder<InitializeResponse>,
                      _cx| async move {
                    let _held = responder;
                    // Never respond; park forever so the channel stays open
                    // and the client's initialize request hangs.
                    std::future::pending::<()>().await;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(channel)
            .await;
    });
}

fn test_config() -> AcpConfig {
    AcpConfig {
        cwd: std::path::PathBuf::from("/tmp"),
        ..AcpConfig::default()
    }
}

/// Like [`test_config`] but with a short handshake bound so the
/// never-answers test fails fast instead of waiting the 30s default.
fn test_config_short_handshake() -> AcpConfig {
    AcpConfig {
        cwd: std::path::PathBuf::from("/tmp"),
        handshake_timeout: Duration::from_millis(200),
        ..AcpConfig::default()
    }
}

#[test]
fn r2f0b_map_session_update_requires_exact_final_answer_phase() {
    fn mapped(phase: Option<&str>) -> Update {
        use agent_client_protocol::v1::schema::ContentChunk;

        let mut meta = serde_json::Map::new();
        if let Some(phase) = phase {
            meta.insert(
                "codex.phase".into(),
                serde_json::Value::String(phase.into()),
            );
        }
        let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new("payload")))
            .message_id("message-id-does-not-prove-final")
            .meta(meta);
        AcpBackend::map_session_update(SessionNotification::new(
            AgentSessionId::from("s"),
            SessionUpdate::AgentMessageChunk(chunk),
        ))
        .expect("text chunk maps")
    }

    assert!(matches!(mapped(Some("final_answer")), Update::FinalAnswer(text) if text == "payload"));
    for phase in [
        None,
        Some("commentary"),
        Some("analysis"),
        Some("FINAL_ANSWER"),
    ] {
        assert!(matches!(mapped(phase), Update::Text(text) if text == "payload"));
    }
}

fn overflow_probe_recorder() -> Arc<
    bridge_core::attempt_activity::SharedAttemptRecorder<
        bridge_core::attempt_activity::SystemMonotonicClock,
    >,
> {
    Arc::new(bridge_core::attempt_activity::SharedAttemptRecorder::new(
        bridge_core::attempt_activity::SystemMonotonicClock::start(),
    ))
}

fn usage_snapshot(used: Option<u64>, size: Option<u64>) -> bridge_core::orch::UsageSnapshot {
    bridge_core::orch::UsageSnapshot {
        used,
        size,
        cost: None,
        terminal: None,
        at_ms: 0,
    }
}

#[test]
fn r2f0b_usage_component_sum_overflow_is_sticky_explicit() {
    let recorder = overflow_probe_recorder();
    let progress = TurnProgress::new(recorder.clone());
    progress.usage(&usage_snapshot(Some(u64::MAX), Some(2)));
    let tally = recorder.tally().expect("tally");
    assert!(
        tally.overflowed,
        "an ACP usage component-sum overflow must become sticky explicit incompleteness"
    );
}

#[test]
fn r2f0b_message_counter_overflow_is_sticky_explicit() {
    let recorder = overflow_probe_recorder();
    let progress = TurnProgress::new(recorder.clone());
    progress.add(
        &progress.message_advance,
        AttemptPhase::Provider,
        ActivityReason::MessageDelta,
        u64::MAX,
    );
    progress.add(
        &progress.message_advance,
        AttemptPhase::Provider,
        ActivityReason::MessageDelta,
        2,
    );
    let tally = recorder.tally().expect("tally");
    assert!(
        tally.overflowed,
        "a local provider counter overflow must become sticky explicit incompleteness"
    );
    assert_eq!(
        tally.max_advance,
        u64::MAX,
        "the overflowed counter must not wrap into a fresh small advance"
    );
}

#[test]
fn r2f0b_bounded_usage_components_never_flag_overflow() {
    let recorder = overflow_probe_recorder();
    let progress = TurnProgress::new(recorder.clone());
    progress.usage(&usage_snapshot(Some(10), Some(20)));
    progress.usage(&usage_snapshot(Some(10), Some(20)));
    let tally = recorder.tally().expect("tally");
    assert!(!tally.overflowed);
    assert_eq!(
        tally.meaningful_progress, 0,
        "usage accounting is not attempt progress"
    );
    assert_eq!(
        tally.activity, 2,
        "usage accounting remains activity even when its high-water advances"
    );
}

#[test]
fn map_session_update_maps_usage_to_update_usage_clock_free() {
    use agent_client_protocol::v1::schema::UsageUpdate;

    let notif = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::UsageUpdate(UsageUpdate::new(14584, 258400)),
    );
    match AcpBackend::map_session_update(notif).expect("usage maps") {
        Update::Usage(s) => {
            assert_eq!(s.used, Some(14584));
            assert_eq!(s.size, Some(258400));
            assert_eq!(s.cost, None);
            assert_eq!(s.at_ms, 0);
        }
        other => panic!("expected Update::Usage, got {other:?}"),
    }
}

const TEST_PREFIX_NONCE: &str = "00112233445566778899aabbccddeeff";
const TEST_PREFIX_TURN: &str = "turn_00112233445566778899aabbccddeeff";

fn prefix_state() -> PrefixTurnState {
    PrefixTurnState::new(
        "producer".to_string(),
        TEST_PREFIX_TURN.to_string(),
        TEST_PREFIX_NONCE.to_string(),
        PrefixAttestationCapability::codex_commit_marker_v1(),
    )
}

fn prefix_meta(inner: serde_json::Value) -> serde_json::Value {
    let mut meta = serde_json::Map::new();
    meta.insert(ATTESTED_PREFIX_META_KEY.to_string(), inner);
    serde_json::Value::Object(meta)
}

fn attested_prefix_meta() -> serde_json::Value {
    prefix_meta(serde_json::json!({
        "schema_version": 1,
        "kind": "attested",
        "issuer_id": ATTESTED_PREFIX_ISSUER_V1,
        "turn_id": TEST_PREFIX_TURN,
        "marker_nonce": TEST_PREFIX_NONCE,
        "process_prefix_bytes": "3",
        "body_len_bytes": "4",
        "body_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
    }))
}

fn unavailable_prefix_meta(reason: &str) -> serde_json::Value {
    prefix_meta(serde_json::json!({
        "schema_version": 1,
        "kind": "unavailable",
        "issuer_id": ATTESTED_PREFIX_ISSUER_V1,
        "turn_id": TEST_PREFIX_TURN,
        "marker_nonce": TEST_PREFIX_NONCE,
        "reason": reason,
    }))
}

fn prefix_notification(update: serde_json::Value) -> SessionNotification {
    serde_json::from_value(serde_json::json!({
        "sessionId": "agent-session",
        "update": update,
    }))
    .expect("prefix control notification deserializes through the ACP SDK")
}

fn prefix_control_notification(meta: serde_json::Value) -> SessionNotification {
    prefix_notification(serde_json::json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": format!("_b2a_apc_control/{TEST_PREFIX_TURN}"),
        "content": {"type": "text", "text": ""},
        "_meta": meta,
    }))
}

fn terminal_binding() -> TurnEvidenceBinding {
    TurnEvidenceBinding {
        generation: 7,
        session_id: "bridge-session".into(),
        turn_id: "turn-evidence".into(),
        attempt_id: "attempt-evidence".into(),
        marker_nonce: "00112233445566778899aabbccddeeff".into(),
    }
}

fn terminal_envelope() -> TurnEvidenceEnvelope {
    let binding = terminal_binding();
    TurnEvidenceEnvelope {
        version: TURN_EVIDENCE_VERSION.into(),
        generation: binding.generation,
        session_id: binding.session_id,
        turn_id: binding.turn_id,
        attempt_id: binding.attempt_id,
        marker_nonce: binding.marker_nonce,
        native_turn_id: "native-turn".into(),
        sequence: 1,
        producer: bridge_core::terminal_evidence::ProducerTerminal::Completed,
        final_presence: bridge_core::terminal_evidence::FinalPresence::Nonempty,
        ordered_notifications_drained: true,
        complete: true,
    }
}

struct DeclarationGatedEvidence {
    inner: SharedTurnEvidence,
    declared: AtomicBool,
}

impl DeclarationGatedEvidence {
    fn new(binding: TurnEvidenceBinding) -> Self {
        Self {
            inner: SharedTurnEvidence::dormant(binding),
            declared: AtomicBool::new(false),
        }
    }
}

impl TerminalEvidenceSink for DeclarationGatedEvidence {
    fn declare_capability(&self, capability: EvidenceCapability) {
        self.inner.declare_capability(capability);
        self.declared.store(true, Ordering::SeqCst);
    }

    fn binding(&self) -> Option<TurnEvidenceBinding> {
        assert!(
            self.declared.load(Ordering::SeqCst),
            "the exact ACP inner must declare before reading the binding"
        );
        self.inner.binding()
    }

    fn accept(
        &self,
        envelope: TurnEvidenceEnvelope,
    ) -> bridge_core::terminal_evidence::EvidenceAcceptance {
        self.inner.accept(envelope)
    }

    fn reject(&self, disposition: EvidenceCompleteness) {
        self.inner.reject(disposition);
    }

    fn close(&self) {
        self.inner.close();
    }

    fn observation(
        &self,
    ) -> (
        EvidenceCompleteness,
        bridge_core::terminal_evidence::ProducerTerminal,
        bridge_core::terminal_evidence::FinalPresence,
        bool,
    ) {
        self.inner.observation()
    }

    fn capability(&self) -> EvidenceCapability {
        self.inner.capability()
    }

    fn record_child_liveness(&self, liveness: bridge_core::terminal_evidence::AcpChildLiveness) {
        self.inner.record_child_liveness(liveness);
    }

    fn child_liveness(&self) -> bridge_core::terminal_evidence::AcpChildLiveness {
        self.inner.child_liveness()
    }

    fn record_deliverable_final(&self) {
        self.inner.record_deliverable_final();
    }

    fn deliverable_final_present(&self) -> bool {
        self.inner.deliverable_final_present()
    }
}

fn terminal_notification(envelope: serde_json::Value) -> SessionNotification {
    let binding = terminal_binding();
    prefix_notification(serde_json::json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": format!("{TURN_EVIDENCE_CONTROL_PREFIX}{}", binding.turn_id),
        "content": {"type": "text", "text": ""},
        "_meta": {(TURN_EVIDENCE_META_KEY): envelope},
    }))
}

#[test]
fn r2f0b_tool_progress_counts_only_real_status_transitions() {
    let progress = TurnProgress::new(Arc::new(NoopAttemptRecorder));
    let started = OrchEventKind::ToolCall {
        tool_call_id: "tool-1".into(),
        title: "bounded".into(),
        kind: "other".into(),
        status: "pending".into(),
        locations: Vec::new(),
        content: None,
    };
    let duplicate = OrchEventKind::ToolCallUpdate {
        tool_call_id: "tool-1".into(),
        title: None,
        kind: None,
        status: Some("pending".into()),
        locations: None,
        content: None,
    };
    let statusless = OrchEventKind::ToolCallUpdate {
        tool_call_id: "tool-1".into(),
        title: Some("metadata-only".into()),
        kind: None,
        status: None,
        locations: None,
        content: None,
    };
    let completed = OrchEventKind::ToolCallUpdate {
        tool_call_id: "tool-1".into(),
        title: None,
        kind: None,
        status: Some("completed".into()),
        locations: None,
        content: None,
    };

    progress.tool_transition(&started);
    progress.tool_transition(&duplicate);
    progress.tool_transition(&statusless);
    progress.tool_transition(&completed);

    assert_eq!(progress.tool_transitions.load(Ordering::Relaxed), 2);
    assert_eq!(progress.tool_states.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn r2f0b_owned_child_output_advances_while_child_is_still_live() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let recorder = Arc::new(bridge_core::attempt_activity::SharedAttemptRecorder::new(
        bridge_core::attempt_activity::SystemMonotonicClock::start(),
    ));
    let progress = Arc::new(TurnProgress::new(recorder.clone()));
    let mut child = OwnedProcessTreeV1::spawn(
            "/bin/sh",
            &[
                "-c",
                "echo READY; read _; printf first >&2; echo FRAGMENT; read _; printf '\n' >&2; echo NEWLINE; read _; printf second >&2; echo SECOND; read _",
            ],
            None,
        )
        .expect("spawn bridge-owned test child");
    let ring = child.stderr_ring();
    let cursor = ring.origin();
    let done = spawn_owned_child_output_sampler(progress, ring.clone(), cursor);
    let stdout = child.child_mut().stdout.take().unwrap();
    let mut stdout = tokio::io::BufReader::new(stdout).lines();
    assert_eq!(stdout.next_line().await.unwrap().as_deref(), Some("READY"));

    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(recorder.tally().unwrap().meaningful_progress, 0);
    child
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"fragment\n")
        .await
        .unwrap();
    assert_eq!(
        stdout.next_line().await.unwrap().as_deref(),
        Some("FRAGMENT")
    );

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if recorder.tally().is_some_and(|tally| tally.activity > 0) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("output activity is observed before child completion");
    assert!(child.child_mut().try_wait().unwrap().is_none());
    assert_eq!(ring.metadata_since(cursor).line_count(), 0);
    assert_eq!(ring.metadata_since(cursor).byte_count(), 5);

    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(recorder.tally().unwrap().activity, 1);

    child
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"newline\n")
        .await
        .unwrap();
    assert_eq!(
        stdout.next_line().await.unwrap().as_deref(),
        Some("NEWLINE")
    );
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(ring.metadata_since(cursor).line_count(), 1);
    assert_eq!(ring.metadata_since(cursor).byte_count(), 6);
    assert_eq!(recorder.tally().unwrap().activity, 2);

    child
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"second\n")
        .await
        .unwrap();
    assert_eq!(stdout.next_line().await.unwrap().as_deref(), Some("SECOND"));
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if recorder.tally().unwrap().activity == 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a distinct unterminated fragment advances monotonically");
    assert_eq!(ring.metadata_since(cursor).byte_count(), 12);

    child
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"exit\n")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), child.child_mut().wait())
        .await
        .expect("child exits")
        .expect("child wait succeeds");
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(ring.metadata_since(cursor).line_count(), 2);
    assert_eq!(ring.metadata_since(cursor).byte_count(), 12);
    assert_eq!(
        recorder.tally().unwrap().activity,
        3,
        "EOF line publication must not recount already observed output activity"
    );
    assert_eq!(recorder.tally().unwrap().meaningful_progress, 0);

    drop(done);
}

#[test]
fn r2f0b_terminal_tombstones_are_bounded_by_exact_turn() {
    let binding = terminal_binding();
    let state = Arc::new(SharedTurnEvidence::unsupported());
    state.configure_v1(binding.clone());
    let sink: Arc<dyn TerminalEvidenceSink> = state;
    let mut tombstones = HashMap::new();

    for index in 0..MAX_EVIDENCE_TOMBSTONES {
        assert!(install_terminal_tombstone(
            &mut tombstones,
            AgentSessionId::from(format!("agent-{index}")),
            binding.clone(),
            sink.clone(),
        ));
    }
    assert_eq!(tombstones.len(), MAX_EVIDENCE_TOMBSTONES);
    assert!(install_terminal_tombstone(
        &mut tombstones,
        AgentSessionId::from("agent-overflow"),
        binding.clone(),
        sink.clone(),
    ));
    assert!(tombstones.contains_key(&(
        AgentSessionId::from("agent-overflow"),
        binding.turn_id.clone(),
    )));
    assert_eq!(tombstones.len(), MAX_EVIDENCE_TOMBSTONES);
    assert!(install_terminal_tombstone(
        &mut tombstones,
        AgentSessionId::from("agent-0"),
        binding,
        sink,
    ));
    assert_eq!(tombstones.len(), MAX_EVIDENCE_TOMBSTONES);
}

#[test]
fn r2f0b_prior_turn_evidence_stays_late_while_next_turn_is_active() {
    let session_id = AgentSessionId::from("agent-session");
    let prior_binding = terminal_binding();
    let prior = Arc::new(SharedTurnEvidence::unsupported());
    prior.configure_v1(prior_binding.clone());
    prior.close();
    assert_eq!(
        prior.observation().0,
        EvidenceCompleteness::Missing,
        "the closed row is sealed before the late envelope"
    );

    let mut tombstones = HashMap::new();
    assert!(install_terminal_tombstone(
        &mut tombstones,
        session_id.clone(),
        prior_binding,
        prior.clone(),
    ));

    let mut active_binding = terminal_binding();
    active_binding.turn_id = "turn-next".into();
    active_binding.attempt_id = "attempt-next".into();
    let notification = terminal_notification(serde_json::to_value(terminal_envelope()).unwrap());
    assert!(
        AcpBackend::parse_terminal_evidence_notification(&notification, &active_binding,).is_none()
    );

    let (sink, parsed) = matching_terminal_tombstone(&tombstones, &session_id, &notification)
        .expect("the exact prior turn remains addressable");
    let acceptance = sink.accept(parsed.expect("prior envelope remains well formed"));
    assert_eq!(
        acceptance,
        bridge_core::terminal_evidence::EvidenceAcceptance::Rejected(EvidenceCompleteness::Late,),
    );
    assert_eq!(
        prior.observation().0,
        EvidenceCompleteness::Missing,
        "late classification cannot repair the sealed row"
    );
}

#[test]
fn r2f0b_prompt_metadata_is_gated_and_terminal_envelope_is_exactly_correlated() {
    let prompt = AcpBackend::prompt_request(
        AgentSessionId::from("agent-session"),
        &[bridge_core::domain::Part {
            text: "hello".into(),
        }],
    );
    let legacy = serde_json::to_value(&prompt).unwrap();
    let unsupported = serde_json::to_value(EvidenceAwarePromptRequest::new(prompt, None)).unwrap();
    assert_eq!(
        unsupported, legacy,
        "unsupported prompt params stay byte-shape identical"
    );

    let binding = terminal_binding();
    let prompt = AcpBackend::prompt_request(
        AgentSessionId::from("agent-session"),
        &[bridge_core::domain::Part {
            text: "hello".into(),
        }],
    );
    let negotiated = serde_json::to_value(EvidenceAwarePromptRequest::new(
        prompt,
        Some(binding.clone()),
    ))
    .unwrap();
    assert_eq!(
        negotiated["_meta"][TURN_EVIDENCE_META_KEY],
        serde_json::to_value(&binding).unwrap()
    );

    let parsed = AcpBackend::parse_terminal_evidence_notification(
        &terminal_notification(serde_json::to_value(terminal_envelope()).unwrap()),
        &binding,
    )
    .expect("reserved terminal frame")
    .expect("well-formed terminal envelope");
    assert!(parsed.validates_for(&binding));

    let malformed = AcpBackend::parse_terminal_evidence_notification(
        &terminal_notification(serde_json::json!({"version": TURN_EVIDENCE_VERSION})),
        &binding,
    );
    assert_eq!(malformed, Some(Err(EvidenceCompleteness::Malformed)));
}

#[test]
fn prefix_control_parser_accepts_valid_attested_metadata() {
    let state = prefix_state();
    let status = AcpBackend::parse_prefix_control_notification(
        &prefix_control_notification(attested_prefix_meta()),
        &state,
    )
    .expect("control status");
    match status {
        PrefixAttestationStatus::AttestedV1(attested) => {
            assert_eq!(attested.issuer_id, ATTESTED_PREFIX_ISSUER_V1);
            assert_eq!(attested.producer_id, "producer");
            assert_eq!(attested.turn_id, TEST_PREFIX_TURN);
            assert_eq!(attested.process_prefix_bytes, 3);
            assert_eq!(attested.body_len_bytes, 4);
            assert_eq!(attested.body_sha256, [0_u8; 32]);
        }
        other => panic!("expected AttestedV1, got {other:?}"),
    }
}

#[test]
fn prefix_control_parser_accepts_valid_unavailable_metadata() {
    let state = prefix_state();
    let status = AcpBackend::parse_prefix_control_notification(
        &prefix_control_notification(unavailable_prefix_meta("multiple_commit_markers")),
        &state,
    )
    .expect("control status");
    match status {
        PrefixAttestationStatus::UnavailableV1(no_attestation) => {
            assert_eq!(no_attestation.producer_id, "producer");
            assert_eq!(no_attestation.turn_id, TEST_PREFIX_TURN);
            assert_eq!(
                no_attestation.reason,
                NoAttestationReason::MultipleCommitMarkers
            );
        }
        other => panic!("expected UnavailableV1, got {other:?}"),
    }
}

#[test]
fn prefix_control_parser_ignores_reserved_meta_without_control_message_id() {
    let state = prefix_state();
    let notif = prefix_notification(serde_json::json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": "ordinary-message",
        "content": {"type": "text", "text": ""},
        "_meta": unavailable_prefix_meta("multiple_commit_markers"),
    }));
    assert!(AcpBackend::parse_prefix_control_notification(&notif, &state).is_none());
}

#[test]
fn prefix_control_parser_rejects_bridge_internal_unavailable_reason() {
    let state = prefix_state();
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(unavailable_prefix_meta("bridge_synthetic_cancellation",)),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::MalformedMetadata,
            ..
        }))
    ));
}

#[test]
fn prefix_control_parser_rejects_wrong_turn_nonce_version_and_meta_shape() {
    let state = prefix_state();

    let wrong_turn = prefix_meta(serde_json::json!({
        "schema_version": 1,
        "kind": "attested",
        "issuer_id": ATTESTED_PREFIX_ISSUER_V1,
        "turn_id": "turn_ffffffffffffffffffffffffffffffff",
        "marker_nonce": TEST_PREFIX_NONCE,
        "process_prefix_bytes": "3",
        "body_len_bytes": "4",
        "body_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
    }));
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(wrong_turn),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::TurnMismatch,
            ..
        }))
    ));

    let wrong_nonce = prefix_meta(serde_json::json!({
        "schema_version": 1,
        "kind": "attested",
        "issuer_id": ATTESTED_PREFIX_ISSUER_V1,
        "turn_id": TEST_PREFIX_TURN,
        "marker_nonce": "ffffffffffffffffffffffffffffffff",
        "process_prefix_bytes": "3",
        "body_len_bytes": "4",
        "body_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
    }));
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(wrong_nonce),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::NonceMismatch,
            ..
        }))
    ));

    let wrong_version = prefix_meta(serde_json::json!({
        "schema_version": 2,
        "kind": "unavailable",
        "issuer_id": ATTESTED_PREFIX_ISSUER_V1,
        "turn_id": TEST_PREFIX_TURN,
        "marker_nonce": TEST_PREFIX_NONCE,
        "reason": "multiple_commit_markers",
    }));
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(wrong_version),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::UnsupportedVersion,
            ..
        }))
    ));

    let missing_meta = prefix_notification(serde_json::json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": format!("_b2a_apc_control/{TEST_PREFIX_TURN}"),
        "content": {"type": "text", "text": ""},
    }));
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(&missing_meta, &state),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::MalformedMetadata,
            ..
        }))
    ));

    let mut extra_meta = attested_prefix_meta();
    extra_meta
        .as_object_mut()
        .unwrap()
        .insert("extra".to_string(), serde_json::json!(true));
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(extra_meta),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::MalformedMetadata,
            ..
        }))
    ));

    let mut extra_inner = attested_prefix_meta();
    extra_inner
        .as_object_mut()
        .unwrap()
        .get_mut(ATTESTED_PREFIX_META_KEY)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert("extra_inner".to_string(), serde_json::json!(true));
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(extra_inner),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::MalformedMetadata,
            ..
        }))
    ));
}

#[test]
fn prefix_control_parser_rejects_control_when_capability_downgraded() {
    let state = PrefixTurnState::new(
        "producer".to_string(),
        TEST_PREFIX_TURN.to_string(),
        TEST_PREFIX_NONCE.to_string(),
        PrefixAttestationCapability::unsupported(CapabilityUnavailableReason::ProtocolDowngrade),
    );
    assert!(matches!(
        AcpBackend::parse_prefix_control_notification(
            &prefix_control_notification(attested_prefix_meta()),
            &state,
        ),
        Some(PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::BackendCapabilityMismatch,
            ..
        }))
    ));
}

#[test]
fn prefix_terminal_status_distinguishes_incapable_downgrade_and_supported_missing_control() {
    let incapable = PrefixTurnState::new(
        "producer".to_string(),
        TEST_PREFIX_TURN.to_string(),
        TEST_PREFIX_NONCE.to_string(),
        PrefixAttestationCapability::unsupported(
            CapabilityUnavailableReason::BackendDeclaredIncapable,
        ),
    );
    assert!(matches!(
        incapable.terminal_status(true),
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::BackendDeclaredIncapable,
            ..
        })
    ));

    let downgraded = PrefixTurnState::new(
        "producer".to_string(),
        TEST_PREFIX_TURN.to_string(),
        TEST_PREFIX_NONCE.to_string(),
        PrefixAttestationCapability::unsupported(CapabilityUnavailableReason::ProtocolDowngrade),
    );
    assert!(matches!(
        downgraded.terminal_status(true),
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::ProtocolDowngrade,
            ..
        })
    ));

    assert!(matches!(
        prefix_state().terminal_status(true),
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::BackendProtocolViolation,
            ..
        })
    ));
    assert!(matches!(
        prefix_state().terminal_status(false),
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::SanitizationNotRequested,
            ..
        })
    ));
}

#[test]
fn prefix_control_parser_records_duplicate_control_as_rejected() {
    let state = prefix_state();
    let first = AcpBackend::parse_prefix_control_notification(
        &prefix_control_notification(attested_prefix_meta()),
        &state,
    )
    .expect("first control");
    let second = AcpBackend::parse_prefix_control_notification(
        &prefix_control_notification(unavailable_prefix_meta("multiple_commit_markers")),
        &state,
    )
    .expect("second control");
    state.record_control(first);
    state.record_control(second);
    assert!(matches!(
        state.terminal_status(true),
        PrefixAttestationStatus::Rejected(RejectedAttestation {
            reason: InvalidAttestationReason::DuplicateControlMetadata,
            ..
        })
    ));
}

#[tokio::test]
async fn prefix_terminal_status_waits_for_racing_control_notification() {
    let state = prefix_state();
    let control = AcpBackend::parse_prefix_control_notification(
        &prefix_control_notification(attested_prefix_meta()),
        &state,
    )
    .expect("control");
    let recorder = state.clone();
    let handle = tokio::spawn(async move {
        tokio::task::yield_now().await;
        recorder.record_control(control);
    });

    let terminal = state.terminal_status_after_control_quiescence(true).await;
    handle.await.unwrap();
    assert!(matches!(terminal, PrefixAttestationStatus::AttestedV1(_)));
}

/// Commit `status` for one enabled-mode completion into a retaining
/// memory store and return the durable bundle (what the audit row keeps).
async fn commit_prefix_terminal_status(
    status: PrefixAttestationStatus,
) -> bridge_core::harvest::HarvestAuditBundleV1 {
    use bridge_core::attestation::HarvestSanitizationMode;
    use bridge_core::harvest::{commit_harvested_completion, CompletionBodyOrigin};
    use bridge_core::task_store::{MemoryTaskStore, TaskStoreHarvestAuditStore};

    let store = TaskStoreHarvestAuditStore::new(Arc::new(MemoryTaskStore::default()));
    let context = bridge_core::ports::TurnContext {
        turn_id: bridge_core::ids::TurnId::parse(TEST_PREFIX_TURN).unwrap(),
        session_id: bridge_core::ids::ContextId::parse("prefix-audit-ctx").unwrap(),
        task_id: None,
        workflow: None,
        node: None,
        attempt: 0,
        agent: "codex".to_string(),
        model: None,
        effort: None,
        mode: None,
        prompt_id: None,
        traceparent: None,
    };
    let committed = commit_harvested_completion(
        &context,
        HarvestSanitizationMode::AttestedPrefixV1,
        &PrefixAttestationCapability::codex_commit_marker_v1(),
        "producer",
        CompletionBodyOrigin::ModelText,
        "whole body".to_string(),
        status,
        &store,
    )
    .await
    .expect("terminal status commits");
    bridge_core::harvest::HarvestAuditStore::get_by_audit_id(&store, &committed.audit_id)
        .await
        .expect("bundle lookup")
        .expect("bundle exists")
}

/// MAJOR-1 regression: classification is causally dependent on the
/// control-frame drain, not on a wall clock. A valid frame recorded well
/// after the old 10 ms window (here 30 ms) must still win because the
/// drain has not been closed. The pre-fix code returned
/// `BackendProtocolViolation` at 10 ms and lost the frame.
#[tokio::test(start_paused = true)]
async fn prefix_terminal_classification_waits_for_drain_not_wall_clock() {
    let state = prefix_state();
    let control = AcpBackend::parse_prefix_control_notification(
        &prefix_control_notification(attested_prefix_meta()),
        &state,
    )
    .expect("control");
    let recorder = state.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        recorder.record_control(control);
    });

    let terminal = state.terminal_status_after_control_quiescence(true).await;
    handle.await.unwrap();
    assert!(matches!(terminal, PrefixAttestationStatus::AttestedV1(_)));
}

/// With the drain closed (route removed, no further record possible) and
/// no control frame observed, the missing-control classification is a
/// legitimate `backend_protocol_violation` — and that is exactly what the
/// committed audit bundle records.
#[tokio::test]
async fn prefix_closed_drain_missing_control_commits_protocol_violation_reason() {
    let state = prefix_state();
    state.close_control();
    let terminal = state.terminal_status_after_control_quiescence(true).await;
    assert!(matches!(
        &terminal,
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::BackendProtocolViolation,
            ..
        })
    ));

    let bundle = commit_prefix_terminal_status(terminal).await;
    assert_eq!(
        bundle.decision.decision,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation
    );
    assert_eq!(
        bundle.decision.reason.as_deref(),
        Some("backend_protocol_violation")
    );
}

/// MAJOR-4 regression: the terminal-audit `requested` flag follows the
/// node's ORIGINAL mode, not the collapsed transport request, and the
/// per-turn state carries the backend's resolved capability — so the
/// audit record distinguishes Off (`sanitization_not_requested`) from
/// enabled-but-incapable (`backend_declared_incapable`, and
/// `protocol_downgrade` for a failed wrapper handshake).
#[tokio::test]
async fn enabled_mode_on_incapable_backend_audits_incapability_not_unrequested() {
    let meta = |mode| bridge_core::permission::TurnMeta {
        context_id: bridge_core::ids::ContextId::parse("ctx-major4").unwrap(),
        generation: 1,
        op: bridge_core::ids::OperationId::parse("op-major4").unwrap(),
        turn_id: bridge_core::ids::TurnId::parse(TEST_PREFIX_TURN).unwrap(),
        requested_mode: mode,
        // Both modes collapse to a Disabled transport request on an
        // incapable backend — the pre-fix code could not tell them apart.
        prefix_attestation_request: PrefixAttestationRequest::Disabled,
        liveness: Default::default(),
    };
    let incapable = PrefixAttestationCapability::unsupported(
        CapabilityUnavailableReason::BackendDeclaredIncapable,
    );

    let (requested, state) = prefix_turn_state_for_meta(
        &meta(HarvestSanitizationMode::AttestedPrefixV1),
        "producer",
        &incapable,
    );
    assert!(requested, "enabled mode must stay requested for the audit");
    state.close_control();
    let enabled_incapable = state
        .terminal_status_after_control_quiescence(requested)
        .await;
    assert!(matches!(
        &enabled_incapable,
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::BackendDeclaredIncapable,
            ..
        })
    ));
    let bundle = commit_prefix_terminal_status(enabled_incapable).await;
    assert_eq!(
        bundle.decision.reason.as_deref(),
        Some("backend_declared_incapable"),
        "enabled-but-incapable must audit its distinct reason code"
    );

    let (requested, state) =
        prefix_turn_state_for_meta(&meta(HarvestSanitizationMode::Off), "producer", &incapable);
    assert!(!requested, "off mode is not a sanitization request");
    state.close_control();
    assert!(matches!(
        state
            .terminal_status_after_control_quiescence(requested)
            .await,
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::SanitizationNotRequested,
            ..
        })
    ));

    let downgraded =
        PrefixAttestationCapability::unsupported(CapabilityUnavailableReason::ProtocolDowngrade);
    let (requested, state) = prefix_turn_state_for_meta(
        &meta(HarvestSanitizationMode::AttestedPrefixV1),
        "producer",
        &downgraded,
    );
    state.close_control();
    assert!(matches!(
        state
            .terminal_status_after_control_quiescence(requested)
            .await,
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::ProtocolDowngrade,
            ..
        })
    ));
}

/// Review-mandated timeout-expired-path test: when a mis-sequenced caller
/// demands the terminal status while the drain is still open and the
/// operational backstop elapses, the audit must NOT claim a backend
/// protocol violation (a valid in-flight frame could still arrive); the
/// committed bundle records the operational `control_drain_timeout`.
#[tokio::test(start_paused = true)]
async fn prefix_undrained_backstop_expiry_commits_operational_timeout_reason() {
    let state = prefix_state();
    let terminal = state.terminal_status_after_control_quiescence(true).await;
    assert!(matches!(
        &terminal,
        PrefixAttestationStatus::UnavailableV1(NoAttestationV1 {
            reason: NoAttestationReason::ControlDrainTimeout,
            ..
        })
    ));

    let bundle = commit_prefix_terminal_status(terminal).await;
    assert_eq!(
        bundle.decision.decision,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation
    );
    assert_eq!(
        bundle.decision.reason.as_deref(),
        Some("control_drain_timeout")
    );
}

#[test]
fn map_rich_plan_toolcall_update() {
    use agent_client_protocol::v1::schema::{
        ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, ToolCall,
        ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
        ToolKind,
    };

    let plan = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::Plan(Plan::new(vec![PlanEntry::new(
            "inspect repo",
            PlanEntryPriority::High,
            PlanEntryStatus::InProgress,
        )])),
    );
    assert!(matches!(
        AcpBackend::map_session_update_rich(&plan),
        Some(bridge_core::orch::OrchEventKind::Plan { .. })
    ));

    let tc = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::ToolCall(ToolCall::new("t1", "read").kind(ToolKind::Read)),
    );
    let Some(bridge_core::orch::OrchEventKind::ToolCall { tool_call_id, .. }) =
        AcpBackend::map_session_update_rich(&tc)
    else {
        panic!("expected rich tool call");
    };
    assert_eq!(tool_call_id, "t1");

    let update = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "t1",
            ToolCallUpdateFields::new()
                .title("read file".to_string())
                .kind(ToolKind::Read)
                .status(ToolCallStatus::Completed)
                .content(Vec::<ToolCallContent>::new())
                .locations(vec![ToolCallLocation::new("src/lib.rs")]),
        )),
    );
    let Some(bridge_core::orch::OrchEventKind::ToolCallUpdate {
        title,
        kind,
        status,
        locations,
        content,
        ..
    }) = AcpBackend::map_session_update_rich(&update)
    else {
        panic!("expected rich tool call update");
    };
    assert_eq!(title.as_deref(), Some("read file"));
    assert_eq!(kind.as_deref(), Some("read"));
    assert_eq!(status.as_deref(), Some("completed"));
    assert_eq!(locations.as_deref(), Some(&["src/lib.rs".to_string()][..]));
    let content = content.expect("empty content patch remains present");
    assert_eq!(content.item_count, 0);
    assert_eq!(content.preview, "");

    let txt = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            "hi",
        )))),
    );
    assert!(AcpBackend::map_session_update_rich(&txt).is_none());
}

#[test]
fn map_rich_caps_content() {
    use agent_client_protocol::v1::schema::{ToolCall, ToolCallContent};

    let big = "x".repeat(10_000);
    let tc = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::ToolCall(ToolCall::new("t", "t").content(vec![ToolCallContent::from(
            ContentBlock::Text(TextContent::new(big)),
        )])),
    );
    let Some(bridge_core::orch::OrchEventKind::ToolCall {
        content: Some(cs), ..
    }) = AcpBackend::map_session_update_rich(&tc)
    else {
        panic!("expected rich tool call content");
    };
    assert!(cs.preview.len() <= RICH_CONTENT_CAP);
}

#[test]
fn map_rich_caps_tool_call_id() {
    use agent_client_protocol::v1::schema::ToolCall;
    // tool_call_id is agent-controlled + persisted into event_json -> must be capped (FIX-11).
    let big_id = "z".repeat(10_000);
    let tc = SessionNotification::new(
        AgentSessionId::from("s"),
        SessionUpdate::ToolCall(ToolCall::new(big_id, "t")),
    );
    let Some(bridge_core::orch::OrchEventKind::ToolCall { tool_call_id, .. }) =
        AcpBackend::map_session_update_rich(&tc)
    else {
        panic!("expected rich tool call");
    };
    assert!(tool_call_id.len() <= RICH_CONTENT_CAP);
}

#[tokio::test]
async fn container_reap_is_idempotent_across_sites_and_noop_without_container() {
    use std::sync::atomic::AtomicUsize;
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let reap_fn: bridge_core::reaper::ReapFn = Arc::new(move |_r, _n| {
        c.fetch_add(1, Ordering::SeqCst);
    });
    let controller =
        ReapController::from_legacy("docker", "a2a-ro-owner-nonce", Arc::clone(&reap_fn));
    let container = Some(controller.clone());
    let reaped = Arc::new(AtomicBool::new(false));
    // escalate_terminate + retire + Drop all firing → still one `docker rm -f`.
    AcpBackend::reap_container(&container, &reaped);
    AcpBackend::reap_container(&container, &reaped);
    AcpBackend::reap_container(&container, &reaped);
    controller.reap_observed().await.unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "reaped at most once across all sites"
    );

    // No container → never reaps.
    let none: Option<ReapController> = None;
    let r2 = Arc::new(AtomicBool::new(false));
    AcpBackend::reap_container(&none, &r2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn spawn_handshake_failure_reaps_the_container() {
    use std::sync::atomic::AtomicUsize;
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let reap_fn: bridge_core::reaper::ReapFn = Arc::new(move |_r, _n| {
        c.fetch_add(1, Ordering::SeqCst);
    });
    let cfg = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(200), // force the timeout fast
        cancel_grace: Duration::from_millis(200),
        container: Some(ContainerReap::from_legacy(
            "docker",
            "a2a-ro-owner-nonce",
            reap_fn,
        )),
        ..AcpConfig::default()
    };
    // /bin/cat starts (OwnedProcessTreeV1 ok) but never answers `initialize` → handshake timeout → spawn Err.
    let res = AcpBackend::spawn("/bin/cat", &[], cfg).await;
    assert!(res.is_err(), "handshake must time out");
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the started container is reaped on the spawn-error path");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_reap_callback_remains_fire_and_forget_on_spawn_failure() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new((StdMutex::new(false), std::sync::Condvar::new()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reap_fn: ReapFn = {
        let entered = Arc::clone(&entered);
        let released = Arc::clone(&released);
        let calls = Arc::clone(&calls);
        Arc::new(move |_runtime, _name| {
            calls.fetch_add(1, Ordering::SeqCst);
            entered.notify_one();
            let (lock, ready) = &*released;
            let mut release = lock.lock().unwrap();
            while !*release {
                release = ready.wait(release).unwrap();
            }
        })
    };
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(50),
        container: Some(ContainerReap::from_legacy(
            "docker",
            "a2a-ro-legacy-fire-and-forget",
            reap_fn,
        )),
        ..AcpConfig::default()
    };

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        AcpBackend::spawn("/bin/cat", &[], config),
    )
    .await;
    if result.is_err() {
        let (lock, ready) = &*released;
        *lock.lock().unwrap() = true;
        ready.notify_all();
        panic!("a legacy fire-and-forget callback must not delay the spawn failure return");
    }
    assert!(
        result.unwrap().is_err(),
        "the ACP handshake must still fail"
    );

    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("the detached legacy callback must still run");
    let (lock, ready) = &*released;
    *lock.lock().unwrap() = true;
    ready.notify_all();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn observed_never_started_container_is_typed_and_joins_failed_reap_after_client_exit() {
    static PATH_NONCE: AtomicU64 = AtomicU64::new(0);
    let pid_path = std::env::temp_dir().join(format!(
        "a2a-bridge-acp-container-client-{}-{}.pid",
        std::process::id(),
        PATH_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&pid_path);
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let client_stopped_before_reap = Arc::new(AtomicBool::new(false));
    let attempt: ReapAttemptFn = {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let client_stopped = Arc::clone(&client_stopped_before_reap);
        let pid_path = pid_path.clone();
        Arc::new(move |_runtime, _name| {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let client_stopped = Arc::clone(&client_stopped);
            let pid_path = pid_path.clone();
            Box::pin(async move {
                let pid = std::fs::read_to_string(pid_path)
                    .ok()
                    .and_then(|value| value.parse::<i32>().ok());
                client_stopped.store(
                    pid.is_some_and(|pid| unsafe { libc::kill(pid, 0) } == -1),
                    Ordering::SeqCst,
                );
                entered.notify_one();
                release.notified().await;
                Err(ReapFailure::Timeout)
            })
        })
    };
    let probe: ContainerStartProbeFn =
        Arc::new(|_runtime, _name| Box::pin(async move { ContainerStartState::NotStarted }));
    let controller =
        ReapController::new("docker", "a2a-ro-created", attempt).with_start_probe(probe);
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(150),
        ..AcpConfig::default()
    };
    let args = [
        "-c",
        "printf '%s' $$ > \"$1\"; exec /bin/cat",
        "a2a-test",
        pid_arg.as_str(),
    ];
    let mut spawn = Box::pin(AcpBackend::spawn_observed_with_container_controller(
        "/bin/sh",
        &args,
        config,
        observer.clone(),
        Some(controller.clone()),
    ));

    tokio::select! {
        _result = &mut spawn => panic!("spawn returned before the reap attempt began"),
        _ = entered.notified() => {}
    }
    assert!(
        client_stopped_before_reap.load(Ordering::SeqCst),
        "the exact docker client process must be reaped before container removal begins"
    );
    tokio::select! {
        _result = &mut spawn => panic!("spawn returned before the joined reap settled"),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    release.notify_one();

    let error = match spawn.await {
        Err(error) => error,
        Ok(_) => panic!("an unstarted container must fail spawn"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Spawn,
        DiagnosticFailureClass::ContainerRuntime,
        false,
    );
    assert_eq!(diagnostic.last_completed_phase(), None);
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::ContainerFallbackCandidate
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "container.runtime.start_timeout"
    );
    assert_eq!(
        diagnostic.causes(),
        &["container cleanup failed: container.reap.timeout"]
    );
    assert_eq!(controller.result(), Some(Err(ReapFailure::Timeout)));
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
    let _ = std::fs::remove_file(pid_path);
}

#[tokio::test]
async fn container_start_deadline_does_not_poll_runtime_after_expiry() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe: ContainerStartProbeFn = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_runtime, _name| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { ContainerStartState::NotStarted })
        })
    };
    let controller = ReapController::new(
        "docker",
        "a2a-ro-deadline",
        Arc::new(|_runtime, _name| Box::pin(async move { Ok(()) })),
    )
    .with_start_probe(probe);
    let mut supervised = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");

    let result = await_container_start(
        Some(&controller),
        &mut supervised,
        tokio::time::Instant::now() + Duration::from_millis(25),
    )
    .await;

    assert_eq!(result, Err(ContainerStartFailure::TimedOut));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the shared deadline must be checked before starting another runtime probe"
    );
    let _ = supervised.terminate(Duration::from_millis(10)).await;
}

#[tokio::test]
async fn observed_not_started_then_client_exit_reports_start_failed() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt: ReapAttemptFn = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_runtime, _name| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        })
    };
    let probe: ContainerStartProbeFn =
        Arc::new(|_runtime, _name| Box::pin(async move { ContainerStartState::NotStarted }));
    let controller =
        ReapController::new("docker", "a2a-ro-client-exited", attempt).with_start_probe(probe);
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(500),
        ..AcpConfig::default()
    };

    let error = match AcpBackend::spawn_observed_with_container_controller(
        "/bin/sh",
        &["-c", "exit 0"],
        config,
        observer.clone(),
        Some(controller.clone()),
    )
    .await
    {
        Err(error) => error,
        Ok(_) => {
            panic!("an exited runtime client cannot publish an unstarted container backend")
        }
    };

    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Spawn,
        DiagnosticFailureClass::ContainerRuntime,
        false,
    );
    assert_eq!(diagnostic.last_completed_phase(), None);
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::ContainerFallbackCandidate
    );
    assert_eq!(diagnostic.code().as_str(), "container.runtime.start_failed");
    assert_eq!(controller.result(), Some(Ok(())));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn unknown_start_observations_preserve_initialize_timeout() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt: ReapAttemptFn = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_runtime, _name| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        })
    };
    let probe_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe: ContainerStartProbeFn = {
        let probe_calls = Arc::clone(&probe_calls);
        Arc::new(move |_runtime, _name| {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { ContainerStartState::Unknown })
        })
    };
    let controller =
        ReapController::new("docker", "a2a-ro-start-unknown", attempt).with_start_probe(probe);
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(350),
        ..AcpConfig::default()
    };

    let error = match AcpBackend::spawn_observed_with_container_controller(
        "/bin/sh",
        &["-c", "cat >/dev/null"],
        config,
        observer.clone(),
        Some(controller.clone()),
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("unknown runtime evidence must preserve the initialize timeout"),
    };

    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Initialize,
        DiagnosticFailureClass::Timeout,
        false,
    );
    assert_eq!(
        diagnostic.last_completed_phase(),
        Some(DiagnosticPhase::Spawn)
    );
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::RetrySameTarget
    );
    assert_eq!(diagnostic.code().as_str(), "acp.initialize.timeout");
    assert_eq!(controller.result(), Some(Ok(())));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        probe_calls.load(Ordering::SeqCst) >= 2,
        "the lifecycle control must preserve its diagnosis across repeated unknown observations"
    );
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
    assert_eq!(events[2].transition().phase(), DiagnosticPhase::Initialize);
    assert_eq!(events[2].transition().status(), PhaseStatus::Started);
    assert_eq!(events[3].transition().phase(), DiagnosticPhase::Initialize);
    assert_eq!(events[3].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn observed_started_container_preserves_initialize_timeout_and_joins_reap() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let attempt: ReapAttemptFn = {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        Arc::new(move |_runtime, _name| {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        })
    };
    let probe: ContainerStartProbeFn =
        Arc::new(|_runtime, _name| Box::pin(async move { ContainerStartState::Started }));
    let controller =
        ReapController::new("docker", "a2a-ro-running", attempt).with_start_probe(probe);
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(100),
        ..AcpConfig::default()
    };
    let mut spawn = Box::pin(AcpBackend::spawn_observed_with_container_controller(
        "/bin/sh",
        &["-c", "cat >/dev/null"],
        config,
        observer.clone(),
        Some(controller.clone()),
    ));

    tokio::select! {
        _result = &mut spawn => panic!("spawn returned before the reap attempt began"),
        _ = entered.notified() => {}
    }
    tokio::select! {
        _result = &mut spawn => panic!("spawn returned before the joined reap settled"),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    release.notify_one();

    let error = match spawn.await {
        Err(error) => error,
        Ok(_) => panic!("a started cat process must still time out during initialize"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Initialize,
        DiagnosticFailureClass::Timeout,
        false,
    );
    assert_eq!(
        diagnostic.last_completed_phase(),
        Some(DiagnosticPhase::Spawn)
    );
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::RetrySameTarget
    );
    assert_eq!(diagnostic.code().as_str(), "acp.initialize.timeout");
    assert_eq!(controller.result(), Some(Ok(())));
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().phase(), DiagnosticPhase::Spawn);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
    assert_eq!(events[2].transition().phase(), DiagnosticPhase::Initialize);
    assert_eq!(events[2].transition().status(), PhaseStatus::Started);
    assert_eq!(events[3].transition().phase(), DiagnosticPhase::Initialize);
    assert_eq!(events[3].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn canceled_spawn_after_not_started_observation_still_owns_ordered_cleanup() {
    static PATH_NONCE: AtomicU64 = AtomicU64::new(0);
    let pid_path = std::env::temp_dir().join(format!(
        "a2a-bridge-acp-pre-settlement-cancel-{}-{}.pid",
        std::process::id(),
        PATH_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&pid_path);
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let observed = Arc::new(tokio::sync::Notify::new());
    let reap_entered = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let client_stopped_before_reap = Arc::new(AtomicBool::new(false));
    let attempt: ReapAttemptFn = {
        let reap_entered = Arc::clone(&reap_entered);
        let calls = Arc::clone(&calls);
        let client_stopped = Arc::clone(&client_stopped_before_reap);
        let pid_path = pid_path.clone();
        Arc::new(move |_runtime, _name| {
            let reap_entered = Arc::clone(&reap_entered);
            let calls = Arc::clone(&calls);
            let client_stopped = Arc::clone(&client_stopped);
            let pid_path = pid_path.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let pid = std::fs::read_to_string(pid_path)
                    .ok()
                    .and_then(|value| value.parse::<i32>().ok());
                client_stopped.store(
                    pid.is_some_and(|pid| unsafe { libc::kill(pid, 0) } == -1),
                    Ordering::SeqCst,
                );
                reap_entered.notify_one();
                Ok(())
            })
        })
    };
    let probe: ContainerStartProbeFn = {
        let observed = Arc::clone(&observed);
        let pid_path = pid_path.clone();
        Arc::new(move |_runtime, _name| {
            let observed = Arc::clone(&observed);
            let pid_path = pid_path.clone();
            Box::pin(async move {
                while !pid_path.exists() {
                    tokio::task::yield_now().await;
                }
                observed.notify_one();
                ContainerStartState::NotStarted
            })
        })
    };
    let controller = ReapController::new("docker", "a2a-ro-pre-settlement-cancel", attempt)
        .with_start_probe(probe);
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_secs(5),
        ..AcpConfig::default()
    };
    let args = [
        "-c",
        "trap '' TERM; printf '%s' $$ > \"$1\"; while :; do sleep 1; done",
        "a2a-test",
        pid_arg.as_str(),
    ];
    let initializer = tokio::sync::OnceCell::<()>::new();
    let controller_for_spawn = controller.clone();
    let mut spawn = Box::pin(initializer.get_or_try_init(|| async move {
        AcpBackend::spawn_observed_with_container_controller(
            "/bin/sh",
            &args,
            config,
            Arc::new(InMemoryDiagnosticObserver::new(8).unwrap()),
            Some(controller_for_spawn),
        )
        .await
        .map(|_| ())
    }));

    tokio::select! {
        _result = &mut spawn => panic!("spawn returned before the pre-start observation"),
        _ = observed.notified() => {}
    }
    assert_eq!(controller.result(), None);
    drop(spawn);

    tokio::time::timeout(Duration::from_secs(2), reap_entered.notified())
        .await
        .expect("canceling before typed failure settlement must still start the exact reap");
    assert!(
        client_stopped_before_reap.load(Ordering::SeqCst),
        "the exact runtime client must exit before the cancellation-owned reap begins"
    );
    assert_eq!(controller.reap_observed().await, Ok(()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let successor_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let successor_count = Arc::clone(&successor_calls);
    initializer
        .get_or_try_init(|| async move {
            successor_count.fetch_add(1, Ordering::SeqCst);
            Ok::<(), BridgeError>(())
        })
        .await
        .expect("the canceled initializer must permit one clean successor");
    assert_eq!(successor_calls.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_file(pid_path);
}

#[test]
fn runtime_shutdown_after_not_started_observation_still_settles_exact_cleanup() {
    static PATH_NONCE: AtomicU64 = AtomicU64::new(0);
    let pid_path = std::env::temp_dir().join(format!(
        "a2a-bridge-acp-runtime-shutdown-{}-{}.pid",
        std::process::id(),
        PATH_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&pid_path);
    let observed = Arc::new(tokio::sync::Notify::new());
    let (settled_tx, settled_rx) = std::sync::mpsc::sync_channel(1);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt: ReapAttemptFn = {
        let calls = Arc::clone(&calls);
        let pid_path = pid_path.clone();
        Arc::new(move |_runtime, _name| {
            let calls = Arc::clone(&calls);
            let pid_path = pid_path.clone();
            let settled_tx = settled_tx.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let pid = std::fs::read_to_string(pid_path)
                    .ok()
                    .and_then(|value| value.parse::<i32>().ok());
                let stopped = pid.is_some_and(|pid| unsafe { libc::kill(pid, 0) } == -1);
                let _ = settled_tx.send(stopped);
                Ok(())
            })
        })
    };
    let probe: ContainerStartProbeFn = {
        let observed = Arc::clone(&observed);
        let pid_path = pid_path.clone();
        Arc::new(move |_runtime, _name| {
            let observed = Arc::clone(&observed);
            let pid_path = pid_path.clone();
            Box::pin(async move {
                while !pid_path.exists() {
                    tokio::task::yield_now().await;
                }
                observed.notify_one();
                ContainerStartState::NotStarted
            })
        })
    };
    let controller =
        ReapController::new("docker", "a2a-ro-runtime-shutdown", attempt).with_start_probe(probe);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let observed_wait = Arc::clone(&observed);
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let controller_for_spawn = controller.clone();
    let task = runtime.spawn(async move {
        let args = [
            "-c",
            "trap '' TERM; printf '%s' $$ > \"$1\"; while :; do sleep 1; done",
            "a2a-test",
            pid_arg.as_str(),
        ];
        AcpBackend::spawn_observed_with_container_controller(
            "/bin/sh",
            &args,
            AcpConfig {
                cwd: std::env::temp_dir(),
                handshake_timeout: Duration::from_secs(5),
                ..AcpConfig::default()
            },
            Arc::new(InMemoryDiagnosticObserver::new(8).unwrap()),
            Some(controller_for_spawn),
        )
        .await
    });
    runtime.block_on(async move {
        tokio::time::timeout(Duration::from_secs(2), observed_wait.notified())
            .await
            .expect("the private runtime must reach a positive pre-start observation");
    });

    drop(runtime);
    drop(task);
    let stopped = settled_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("runtime shutdown must still settle the exact named reap");
    assert!(
        stopped,
        "the exact client must exit before shutdown-time reap"
    );
    assert_eq!(controller.result(), Some(Ok(())));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_file(pid_path);
}

#[test]
fn runtime_shutdown_during_error_settlement_still_settles_exact_cleanup() {
    static PATH_NONCE: AtomicU64 = AtomicU64::new(0);
    let pid_path = std::env::temp_dir().join(format!(
        "a2a-bridge-acp-settlement-shutdown-{}-{}.pid",
        std::process::id(),
        PATH_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&pid_path);
    let (settled_tx, settled_rx) = std::sync::mpsc::sync_channel(1);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt: ReapAttemptFn = {
        let calls = Arc::clone(&calls);
        let pid_path = pid_path.clone();
        Arc::new(move |_runtime, _name| {
            let calls = Arc::clone(&calls);
            let pid_path = pid_path.clone();
            let settled_tx = settled_tx.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let pid = std::fs::read_to_string(pid_path)
                    .ok()
                    .and_then(|value| value.parse::<i32>().ok());
                let stopped = pid.is_some_and(|pid| unsafe { libc::kill(pid, 0) } == -1);
                let _ = settled_tx.send(stopped);
                Ok(())
            })
        })
    };
    let probe: ContainerStartProbeFn =
        Arc::new(|_runtime, _name| Box::pin(async move { ContainerStartState::NotStarted }));
    let controller = ReapController::new("docker", "a2a-ro-settlement-shutdown", attempt)
        .with_start_probe(probe);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let controller_for_spawn = controller.clone();
    let task = runtime.spawn(async move {
        let args = [
            "-c",
            "trap '' TERM; printf '%s' $$ > \"$1\"; while :; do sleep 1; done",
            "a2a-test",
            pid_arg.as_str(),
        ];
        AcpBackend::spawn_observed_with_container_controller(
            "/bin/sh",
            &args,
            AcpConfig {
                cwd: std::env::temp_dir(),
                handshake_timeout: Duration::from_millis(50),
                ..AcpConfig::default()
            },
            Arc::new(InMemoryDiagnosticObserver::new(8).unwrap()),
            Some(controller_for_spawn),
        )
        .await
    });
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !pid_path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the private runtime must publish the supervised client pid");
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    assert_eq!(controller.result(), None);
    drop(runtime);
    drop(task);
    let stopped = settled_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("runtime shutdown during settlement must still run the exact named reap");
    assert!(stopped, "the exact client must exit before settlement reap");
    assert_eq!(controller.result(), Some(Ok(())));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_file(pid_path);
}

#[tokio::test]
async fn canceled_spawn_cannot_interrupt_ordered_container_cleanup_flight() {
    static PATH_NONCE: AtomicU64 = AtomicU64::new(0);
    let pid_path = std::env::temp_dir().join(format!(
        "a2a-bridge-acp-canceled-container-client-{}-{}.pid",
        std::process::id(),
        PATH_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&pid_path);
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let reap_entered = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt: ReapAttemptFn = {
        let reap_entered = Arc::clone(&reap_entered);
        let calls = Arc::clone(&calls);
        Arc::new(move |_runtime, _name| {
            let reap_entered = Arc::clone(&reap_entered);
            let calls = Arc::clone(&calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                reap_entered.notify_one();
                Ok(())
            })
        })
    };
    let probe: ContainerStartProbeFn =
        Arc::new(|_runtime, _name| Box::pin(async move { ContainerStartState::NotStarted }));
    let controller =
        ReapController::new("docker", "a2a-ro-canceled", attempt).with_start_probe(probe);
    let config = AcpConfig {
        cwd: std::env::temp_dir(),
        handshake_timeout: Duration::from_millis(100),
        ..AcpConfig::default()
    };
    let args = [
        "-c",
        "trap '' TERM; printf '%s' $$ > \"$1\"; while :; do sleep 1; done",
        "a2a-test",
        pid_arg.as_str(),
    ];
    let mut spawn = Box::pin(AcpBackend::spawn_observed_with_container_controller(
        "/bin/sh",
        &args,
        config,
        Arc::new(InMemoryDiagnosticObserver::new(8).unwrap()),
        Some(controller.clone()),
    ));

    tokio::select! {
        _result = &mut spawn => panic!("TERM-ignoring client returned before its cleanup grace"),
        ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if pid_path.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }) => ready.expect("the supervised client must publish its pid"),
    }
    tokio::select! {
        _result = &mut spawn => panic!("TERM-ignoring client returned before SIGKILL escalation"),
        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
    }
    assert_eq!(controller.result(), None);
    drop(spawn);

    tokio::time::timeout(Duration::from_secs(2), reap_entered.notified())
        .await
        .expect("canceling the waiter must not cancel the ordered cleanup flight");
    assert_eq!(controller.reap_observed().await, Ok(()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let pid = std::fs::read_to_string(&pid_path)
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    let _ = std::fs::remove_file(pid_path);
}

#[tokio::test]
async fn connect_runs_initialize_and_captures_agent_capabilities() {
    // Fake agent advertises one auth method; assert the backend captured the
    // negotiated InitializeResponse (caps + auth methods) over the transport seam.
    let (client_side, agent_side) = Channel::duplex();
    let resp = InitializeResponse::new(ProtocolVersion::V1)
        .agent_capabilities(AgentCapabilities::default())
        .auth_methods(vec![AuthMethod::Agent(AuthMethodAgent::new(
            AuthMethodId::new("oauth"),
            "OAuth",
        ))]);
    spawn_fake_agent(agent_side, resp);

    let be = AcpBackend::connect(client_side, test_config())
        .await
        .expect("initialize handshake succeeds");

    assert!(
        be.agent_capabilities().is_some(),
        "SDK path must capture agent capabilities"
    );
    let methods = be.auth_methods().expect("auth methods captured");
    assert_eq!(methods.len(), 1, "advertised auth method round-trips");
}

#[test]
fn r2f0b_initialize_metadata_explicitly_negotiates_terminal_evidence_v1() {
    let unsupported = InitializeResponse::new(ProtocolVersion::V1)
        .agent_capabilities(AgentCapabilities::default());
    assert_eq!(
        terminal_evidence_capability_from_initialize(&unsupported),
        EvidenceCapability::Unsupported
    );

    let mut wire = serde_json::to_value(unsupported).unwrap();
    wire.as_object_mut().unwrap().insert(
        "_meta".into(),
        serde_json::json!({(TURN_EVIDENCE_VERSION): true}),
    );
    let advertised: InitializeResponse = serde_json::from_value(wire).unwrap();
    assert_eq!(
        terminal_evidence_capability_from_initialize(&advertised),
        EvidenceCapability::V1
    );

    let mut malformed_wire = serde_json::to_value(&advertised).unwrap();
    malformed_wire.as_object_mut().unwrap().insert(
        "_meta".into(),
        serde_json::json!({(TURN_EVIDENCE_VERSION): "v2"}),
    );
    let malformed: InitializeResponse = serde_json::from_value(malformed_wire).unwrap();
    assert_eq!(
        terminal_evidence_capability_from_initialize(&malformed),
        EvidenceCapability::MalformedAdvertisement
    );
}

#[tokio::test]
async fn connect_records_backend_declared_incapable_prefix_diagnostic() {
    let (client_side, agent_side) = Channel::duplex();
    spawn_fake_agent(
        agent_side,
        InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(AgentCapabilities::default()),
    );
    let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
    let be = AcpBackend::connect_observed(client_side, test_config(), observer.clone())
        .await
        .unwrap();
    assert_eq!(
        be.prefix_attestation_capability(),
        PrefixAttestationCapability::unsupported(
            CapabilityUnavailableReason::BackendDeclaredIncapable
        )
    );
    let events = observer.snapshot().await;
    assert!(
        events.iter().any(|event| {
            event.transition().phase() == DiagnosticPhase::Initialize
                && event.transition().status() == PhaseStatus::Skipped
                && event.transition().code().map(|code| code.as_str())
                    == Some("acp.prefix_attestation.backend_declared_incapable")
        }),
        "connect must record the incapable prefix diagnostic, got {events:?}"
    );
}

#[tokio::test]
async fn prefix_capability_handshake_missing_private_response_downgrades() {
    let (client_side, agent_side) = Channel::duplex();
    spawn_fake_agent(
        agent_side,
        InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(AgentCapabilities::default()),
    );
    let mut config = test_config();
    config.prefix_attestation_transport = PrefixAttestationTransport::PackagedCodexAcpAttested;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
    let be = AcpBackend::connect_observed(client_side, config, observer.clone())
        .await
        .unwrap();
    assert_eq!(
        be.prefix_attestation_capability(),
        PrefixAttestationCapability::unsupported(CapabilityUnavailableReason::ProtocolDowngrade)
    );
    let events = observer.snapshot().await;
    assert!(
        events.iter().any(|event| {
            event.transition().phase() == DiagnosticPhase::Initialize
                && event.transition().status() == PhaseStatus::Skipped
                && event.transition().code().map(|code| code.as_str())
                    == Some("acp.prefix_attestation.protocol_downgrade")
        }),
        "connect must record the protocol downgrade prefix diagnostic, got {events:?}"
    );
}

#[tokio::test]
async fn capabilities_maps_agent_session_capabilities() {
    let (client_side, agent_side) = Channel::duplex();
    let agent_caps = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new()),
        );
    spawn_fake_agent(
        agent_side,
        InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(agent_caps),
    );

    let be = AcpBackend::connect(client_side, test_config())
        .await
        .expect("initialize handshake succeeds");

    assert_eq!(
        be.capabilities(),
        bridge_core::orch::AgentSessionCaps {
            load_session: true,
            resume: true,
            close: true,
            list: true,
            delete: false,
        }
    );
}

#[tokio::test]
async fn connect_errors_when_agent_never_answers() {
    // Agent side is dropped immediately -> initialize never completes -> AgentCrashed.
    let (client_side, agent_side) = Channel::duplex();
    drop(agent_side);
    match AcpBackend::connect(client_side, test_config()).await {
        Err(error) => {
            assert_agent_failure(
                &error,
                DiagnosticPhase::Initialize,
                DiagnosticFailureClass::Transport,
                false,
            );
        }
        Ok(_) => panic!("expected a failure when the agent never answers initialize"),
    }
}

// I1: a *hung* agent (channel open, no initialize reply) must NOT hang us
// forever — the bounded handshake returns an error within the timeout.
#[tokio::test]
async fn connect_times_out_when_agent_opens_but_never_answers_initialize() {
    let (client_side, agent_side) = Channel::duplex();
    // Agent connects (channel stays open) but never responds to initialize.
    spawn_hung_agent(agent_side);

    // Bound the whole call so a regression (no handshake timeout) fails the
    // test instead of hanging the suite.
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        AcpBackend::connect(client_side, test_config_short_handshake()),
    )
    .await
    .expect("connect must return within the handshake bound, not hang");

    match outcome {
        Err(error) => {
            assert_agent_failure(
                &error,
                DiagnosticPhase::Initialize,
                DiagnosticFailureClass::Timeout,
                false,
            );
        }
        Ok(_) => panic!("expected an error when the agent never answers initialize"),
    }
}

#[tokio::test]
async fn observed_initialize_timeout_fails_initialize_before_authenticate() {
    let (client_side, agent_side) = Channel::duplex();
    spawn_hung_agent(agent_side);
    let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());

    let error = match AcpBackend::connect_observed(
        client_side,
        test_config_short_handshake(),
        observer.clone(),
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("hung initialize must fail"),
    };
    let BridgeError::AgentFailure { diagnostic } = error else {
        panic!("observed initialize timeout must be structured, got {error:?}");
    };
    assert_eq!(diagnostic.failed_phase(), DiagnosticPhase::Initialize);
    assert_eq!(diagnostic.class(), DiagnosticFailureClass::Timeout);
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::RetrySameTarget
    );
    assert!(!diagnostic.prompt_may_have_been_accepted());

    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().phase(), DiagnosticPhase::Initialize);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().phase(), DiagnosticPhase::Initialize);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
    assert!(events
        .iter()
        .all(|event| event.transition().phase() != DiagnosticPhase::Authenticate));
}

#[tokio::test]
async fn observed_spawn_failure_is_agent_process_and_never_initializes() {
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let error = match AcpBackend::spawn_observed(
        "/definitely/not/an/a2a-bridge-agent",
        &[],
        test_config(),
        observer.clone(),
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("missing executable must fail spawn"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Spawn,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::RetrySameTarget
    );
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
    assert!(events
        .iter()
        .all(|event| event.transition().phase() == DiagnosticPhase::Spawn));
}

#[tokio::test]
async fn connected_backend_does_not_retain_initialization_observer() {
    let (client_side, agent_side) = Channel::duplex();
    spawn_fake_agent(
        agent_side,
        InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(AgentCapabilities::default()),
    );
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let observer_dyn: Arc<dyn DiagnosticObserver> = observer.clone();
    let weak = Arc::downgrade(&observer_dyn);
    let backend = AcpBackend::connect_observed(client_side, test_config(), observer_dyn)
        .await
        .unwrap();
    drop(observer);
    assert!(
        weak.upgrade().is_none(),
        "cached backend must not retain its initialization observer"
    );
    drop(backend);
}

#[tokio::test]
async fn from_child_installs_configured_stderr_redactor_on_adopted_process() {
    const SECRET: &str = "from-child-known-secret";
    let process = OwnedProcessTreeV1::spawn(
            "/bin/sh",
            &[
                "-c",
                r#"echo from-child-known-secret 1>&2; IFS= read -r request; \
                   id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([^,}]*\).*/\1/p'); \
                   printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"; \
                   echo from-child-known-secret 1>&2; sleep 30"#,
            ],
            None,
        )
        .unwrap();
    let ring = process.stderr_ring();
    for _ in 0..100 {
        if ring.metadata_since(ring.origin()).line_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        ring.metadata_since(ring.origin()).line_count(),
        1,
        "the first stderr line must predate adoption"
    );

    let backend = tokio::time::timeout(
        Duration::from_secs(2),
        AcpBackend::from_child(
            process,
            AcpConfig {
                diagnostic_redactor: DiagnosticRedactor::new([SECRET]),
                ..test_config()
            },
        ),
    )
    .await
    .expect("scripted child must answer initialize")
    .expect("from_child must adopt a conformant process");
    let adopted_ring = backend.stderr_ring.as_ref().expect("adopted stderr ring");
    for _ in 0..100 {
        if adopted_ring
            .metadata_since(adopted_ring.origin())
            .line_count()
            == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let debug = format!("{adopted_ring:?}");
    assert!(
        debug.contains("known_value_count: 1"),
        "from_child must install the configured policy on the actual adopted ring: {debug}"
    );
    assert!(!debug.contains(SECRET), "safe Debug must not reveal values");
    assert_eq!(
        adopted_ring
            .metadata_since(adopted_ring.origin())
            .line_count(),
        2,
        "the same adopted ring must drain stderr before and after initialization"
    );
}

#[tokio::test]
async fn from_child_initialize_failure_preserves_bounded_stderr_metadata() {
    const SECRET: &str = "from-child-initialize-secret";
    let process = OwnedProcessTreeV1::spawn(
            "/bin/sh",
            &[
                "-c",
                r#"echo from-child-initialize-secret 1>&2; IFS= read -r request; \
                   id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([^,}]*\).*/\1/p'); \
                   printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"initialize rejected"}}\n' "$id"; \
                   sleep 30"#,
            ],
            None,
        )
        .unwrap();
    let ring = process.stderr_ring();
    for _ in 0..100 {
        if ring.metadata_since(ring.origin()).line_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ring.metadata_since(ring.origin()).line_count(), 1);

    let error = match tokio::time::timeout(
        Duration::from_secs(2),
        AcpBackend::from_child(
            process,
            AcpConfig {
                diagnostic_redactor: DiagnosticRedactor::new([SECRET]),
                ..test_config()
            },
        ),
    )
    .await
    .expect("scripted child must reject initialize promptly")
    {
        Err(error) => error,
        Ok(_) => panic!("rejected initialize must fail from_child"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Initialize,
        DiagnosticFailureClass::Transport,
        false,
    );
    let json = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(json["stderr_observed"], true);
    assert_eq!(json["stderr_line_count"], 1);
    assert_eq!(json["stderr_scope"], "process");
    assert!(json.get("stderr_tail").is_none());
    assert!(!serde_json::to_string(&json).unwrap().contains(SECRET));
}

// B1: `spawn` must HOLD the OwnedProcessTreeV1 child for the backend's lifetime.
// Before the fix, `OwnedProcessTreeV1` (kill_on_drop) was dropped when `spawn`
// returned, SIGKILLing the child immediately. We cannot run a real ACP
// agent here, so we drive the same `OwnedProcessTreeV1::spawn` path through a long-
// lived child and assert: (a) the backend retains `supervised.is_some()`,
// and (b) the child is still alive (not reaped/SIGKILLed) shortly after.
#[tokio::test]
async fn spawn_holds_child_alive_after_returning() {
    // A long-lived child (`cat` blocks reading stdin), driven through the
    // exact `OwnedProcessTreeV1::spawn` + pipe-`take()` seam that `spawn` uses, then
    // held on the backend struct mirroring `spawn`'s end state.
    let mut supervised = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");
    let pid = supervised.pid();
    // Take the pipes exactly as `spawn` does (also exercises the I3 seam).
    let mut child = supervised.child_mut();
    let _stdin = child
        .stdin
        .take()
        .ok_or_else(|| BridgeError::agent_crashed("test: stdin unavailable"))
        .unwrap();
    let _stdout = child
        .stdout
        .take()
        .ok_or_else(|| BridgeError::agent_crashed("test: stdout unavailable"))
        .unwrap();
    drop(child);

    let backend = AcpBackend {
        opencode_adapter: false,
        conn: None,
        supervised: Arc::new(StdMutex::new(Some(supervised))),
        stderr_ring: None,
        config: None,
        container_reap: None,
        reaped: Arc::new(AtomicBool::new(false)),
        unavailable: Arc::new(AtomicBool::new(false)),
        dispatch_gate: Arc::new(StdMutex::new(())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        session_catalogs: Arc::new(StdMutex::new(HashMap::new())),
        delivered_redaction_values: Arc::new(StdMutex::new(HashSet::new())),
        session_cfg: Arc::new(StdMutex::new(HashMap::new())),
        pending_turn_meta: StdMutex::new(HashMap::new()),
        pending_turn_liveness: StdMutex::new(HashMap::new()),
        prefix_attestation_capability: PrefixAttestationCapability::default(),
        terminal_evidence_capability: EvidenceCapability::Unsupported,
        policy: Arc::new(StdMutex::new(
            Arc::new(AutoApprovePolicy) as Arc<dyn PolicyEngine>
        )),
        permission_registry: Arc::new(StdMutex::new(None)),
        perm_timeout_ms: Arc::new(AtomicU64::new(120_000)),
        prompt_snapshot_hook: StdMutex::new(None),
        prompt_entry_hook: StdMutex::new(None),
        before_process_redactor_hook: StdMutex::new(None),
        fail_deferred_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_process_owner_attach: Arc::new(AtomicBool::new(false)),
        fail_process_owner_detach: Arc::new(AtomicBool::new(false)),
    };

    assert!(
        backend.supervised.lock().unwrap().is_some(),
        "backend must retain the OwnedProcessTreeV1 child (B1)"
    );

    // Give an erroneous kill_on_drop time to fire, then confirm the child is
    // still alive. signal 0 succeeds => the OS still has this owned process
    // (not SIGKILLed+reaped). This is the regression the BLOCKER describes:
    // before the fix, the local `supervised` dropped at `spawn`'s end and
    // the child was killed here.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
    assert!(
        alive,
        "child must still be alive after spawn returns (B1: not SIGKILLed on drop)"
    );

    // Clean up deterministically (SIGTERM->reap), leaving no zombie.
    let taken = backend.supervised.lock().unwrap().take();
    if let Some(s) = taken {
        let _ = s.terminate(Duration::from_millis(100)).await;
    }
}

// ── Recording fake agent (session/new lazy-once, cancel-latch, turn order) ──
//
// A single in-process fake agent that RECORDS the requests it receives, so
// Task-2 tests can assert protocol-level invariants:
//   * `new_session_calls`  — count of `session/new` (exactly-once minting).
//   * `new_session_gate`   — an awaitable barrier the agent waits on BEFORE
//                            replying to `session/new`, so a test can open
//                            the concurrent/racing window deterministically.
//   * `cancels`            — agent session ids seen via `session/cancel`
//                            (the cancel-latch must land one here).
//   * `prompt_starts/ends` — prompt-turn ordering, to prove turns run
//                            sequentially (non-interleaved) under the lock.
// Tasks 3/4 reuse this harness for prompt streaming / cancel completion.
// `CancelNotification`, `NewSessionRequest`, `AgentSessionId` are already in
// scope via `super::*`; import only the agent-side response/prompt types.
use agent_client_protocol::v1::schema::{
    AuthenticateRequest, AuthenticateResponse, CloseSessionResponse, ContentChunk,
    NewSessionResponse, PermissionOption, PermissionOptionId, PromptRequest, PromptResponse,
    RequestPermissionRequest, RequestPermissionResponse, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigSelectOption, SessionInfoUpdate, SessionMode,
    SessionModeState, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, StopReason, ToolCall, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind, Usage,
};
use bridge_core::domain::Effort;
use std::sync::atomic::AtomicUsize;
use tokio::sync::Notify;

/// A scripted `session/update` the fake agent emits mid-turn, before it
/// returns the `PromptResponse`. Lets a test drive the streaming fan-in:
/// text chunks (modeled) and rich/unmodeled variants (thought / tool call).
#[derive(Clone)]
enum ScriptedUpdate {
    /// `session/update` with an `agent_message_chunk` carrying this text.
    Text(&'static str),
    /// `session/update` with an `agent_thought_chunk` (unmodeled → dropped).
    Thought(&'static str),
    /// Pause before the next scripted update/terminal response.
    Delay(Duration),
    /// `session/update` with an empty `plan` (unmodeled → dropped).
    Plan,
    /// `session/update` with a tool call (rich side-channel when observed).
    ToolCall,
    /// `session/update` with a context-window `usage_update`.
    Usage(u64, u64),
    /// `session/update` with a `usage_update` carrying an optional `(amount, currency)` cost.
    UsageCost(u64, u64, Option<(f64, &'static str)>),
    /// `session/update` with a `tool_call` for this raw id and status.
    OpenTool(String, ToolCallStatus),
    /// `session/update` with a `tool_call_update` for this raw id and status.
    ToolStatus(String, ToolCallStatus),
    /// Park the turn for good, whatever arrives: an agent that ignores `session/cancel`.
    Hang,
}

#[derive(Default)]
struct CountingSink {
    records: AtomicUsize,
}

impl CountingSink {
    fn records(&self) -> usize {
        self.records.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RichEventSink for CountingSink {
    fn record(&self, _kind: OrchEventKind) {
        self.records.fetch_add(1, Ordering::SeqCst);
    }

    async fn flush(&self) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[derive(Clone)]
struct Recorder {
    /// Number of `session/new` requests the agent received.
    new_session_calls: Arc<AtomicUsize>,
    /// Released to let a pending `session/new` reply proceed. When `None`,
    /// `session/new` replies immediately.
    new_session_gate: Arc<Notify>,
    /// Whether `session/new` should wait on the gate before replying.
    gate_new_session: Arc<AtomicBool>,
    /// Fires when a `session/new` handler ENTERS (before it awaits the gate),
    /// so a driver can deterministically know the mint is in flight without
    /// sleeping. Used to order create/cancel + concurrency races.
    new_session_started: Arc<Notify>,
    /// The agent-minted session id the fake returns from `session/new`.
    minted_id: &'static str,
    /// When set, append the mint sequence so multi-session tests exercise
    /// distinct agent-side session ids on one shared connection.
    unique_minted_ids: Arc<AtomicBool>,
    /// Agent session ids observed via `session/cancel` notifications.
    cancels: Arc<Mutex<Vec<String>>>,
    /// Fires every time a `session/cancel` is recorded (for awaiting it).
    cancel_seen: Arc<Notify>,
    /// Ordered log of prompt-turn events ("start", "end") to detect overlap.
    prompt_log: Arc<Mutex<Vec<&'static str>>>,
    /// Released to let an in-flight prompt turn complete (per-turn barrier).
    prompt_gate: Arc<Notify>,
    /// Fires when a prompt turn STARTS, so the driver can sequence turns.
    prompt_started: Arc<Notify>,
    /// Whether the prompt handler waits on `prompt_gate` before responding.
    /// Default `false` (respond immediately, after emitting any updates), so
    /// streaming tests don't have to drive the gate. The turn-ordering test
    /// sets it `true` to hold turns open.
    gate_prompt: Arc<AtomicBool>,
    /// Whether the prompt handler FAILS the turn (responds with a JSON-RPC
    /// error instead of a `PromptResponse`), so the client's `send_request`
    /// returns `Err` — driving the transport/agent-error path deterministically.
    fail_prompt: Arc<AtomicBool>,
    /// Optional structured JSON-RPC error returned when `fail_prompt` is set.
    /// `None` preserves the legacy internal-error fixture.
    prompt_error: Arc<Mutex<Option<AcpError>>>,
    /// Scripted `session/update`s the prompt handler emits (in order) BEFORE
    /// it returns the `PromptResponse`. Empty by default.
    prompt_updates: Arc<Mutex<Vec<ScriptedUpdate>>>,
    /// Per agent session id, a script emitted instead of `prompt_updates`
    /// for that session's turns, so sessions sharing one connection can
    /// behave differently. Empty by default.
    session_updates: Arc<Mutex<HashMap<String, Vec<ScriptedUpdate>>>>,
    /// The `StopReason` the prompt handler returns. `EndTurn` by default.
    stop_reason: Arc<Mutex<StopReason>>,
    /// Optional terminal `PromptResponse.usage` token totals.
    terminal_usage: Arc<Mutex<Option<(u64, u64, u64)>>>,
    /// When set, the prompt handler WAITS for a `session/cancel` to arrive
    /// (awaits `cancel_arrived`) AFTER emitting its updates and BEFORE
    /// responding — modeling a real agent that only ends the turn once it has
    /// observed the cancel, returning whatever `stop_reason` is configured
    /// (typically `StopReason::Cancelled`). Proves completion is the RESULT,
    /// not the notification send.
    wait_cancel_before_respond: Arc<AtomicBool>,
    /// When set (with `wait_cancel_before_respond`), the prompt handler NEVER
    /// responds after observing the cancel — it parks forever, modeling a hung
    /// agent that ignores `session/cancel`. The backend must then escalate
    /// (terminate) to unblock the turn.
    hang_after_cancel: Arc<AtomicBool>,
    /// Fires when a `session/cancel` is recorded, used by the prompt handler
    /// to await the cancel deterministically (separate from `cancel_seen`,
    /// which the test driver awaits, so neither consumes the other's permit).
    cancel_arrived: Arc<Notify>,

    // ── Task 5: reverse `session/request_permission` ──────────────────────
    /// When set, the prompt handler issues a `session/request_permission`
    /// request BACK to the client (mid-turn) before ending the turn, offering
    /// the options scripted in `permission_options`, and records the client's
    /// reply in `permission_reply`.
    request_permission: Arc<AtomicBool>,
    /// The options the reverse permission request offers (order preserved).
    permission_options: Arc<Mutex<Vec<PermissionOption>>>,
    /// The tool call id of each reverse permission request, all issued at once.
    /// `["tool-1"]` by default: one request.
    permission_tool_ids: Arc<Mutex<Vec<&'static str>>>,
    /// The client's reply to the reverse permission request:
    /// `Some(Some(option_id))` = Selected; `Some(None)` = Cancelled; `None` =
    /// no reply recorded yet (request not issued / still in flight / errored).
    permission_reply: Arc<Mutex<Option<Option<String>>>>,
    /// Fires once the client's permission reply has been recorded.
    permission_replied: Arc<Notify>,
    /// When set (with `request_permission`), the prompt handler emits its
    /// scripted text chunks + ends the turn ONLY AFTER it has received the
    /// permission reply — modeling a real agent that gates the rest of the
    /// turn on the permission decision. Proves the client's permission handler
    /// did NOT stall the dispatch loop (otherwise the reply, and hence these
    /// chunks + the PromptResponse, could never arrive → the test hangs).
    gate_turn_on_permission: Arc<AtomicBool>,
    /// Fires when the reverse permission request handler ENTERS (request about
    /// to be sent to the client), so a test can sequence deterministically.
    permission_requested: Arc<Notify>,

    // ── Task 6: set_mode / authenticate ───────────────────────────────────
    /// Mode ids observed via `session/set_mode` requests (in order).
    set_modes: Arc<Mutex<Vec<String>>>,
    /// Fires every time a `session/set_mode` is recorded.
    set_mode_seen: Arc<Notify>,
    /// When set, the `session/set_mode` handler REJECTS the request with a
    /// JSON-RPC error (modeling an agent that does not know the mode id).
    reject_set_mode: Arc<AtomicBool>,
    /// Whether `session/set_mode` waits on `set_mode_gate` before replying,
    /// holding a mint in its configuration phase (and, because handlers run
    /// on the agent's dispatch loop, every later frame behind it).
    gate_set_mode: Arc<AtomicBool>,
    /// Released to let a gated `session/set_mode` reply proceed.
    set_mode_gate: Arc<Notify>,
    /// Model ids observed via `session/set_model` requests (in order).
    set_models: Arc<Mutex<Vec<String>>>,
    /// Fires every time a `session/set_model` is recorded.
    set_model_seen: Arc<Notify>,
    /// When set, the `session/set_model` handler REJECTS the request.
    reject_set_model: Arc<AtomicBool>,
    /// Auth-method ids observed via `authenticate` requests (in order).
    authenticates: Arc<Mutex<Vec<String>>>,
    /// When set, the `authenticate` handler REJECTS with a JSON-RPC error
    /// (modeling an auth failure). The backend surfaces a structured authentication failure.
    reject_authenticate: Arc<AtomicBool>,
    /// Auth methods the fake agent advertises in its `initialize` response.
    auth_methods: Arc<Mutex<Vec<AuthMethod>>>,
    /// Optional SDK session mode state advertised from `session/new`.
    session_modes: Arc<Mutex<Option<SessionModeState>>>,
    /// Optional ACP `models` state advertised from `session/new`.
    session_models: Arc<Mutex<Option<SessionModelState>>>,

    // ── Increment 3b: session/set_config_option (effort) ──────────────────
    /// `(config_id, value_id)` pairs observed via `session/set_config_option`.
    set_config_options: Arc<Mutex<Vec<(String, String)>>>,
    /// Fires every time a `session/set_config_option` is recorded.
    set_config_seen: Arc<Notify>,
    /// Whether `session/set_config_option` waits on `set_config_gate`
    /// before replying. The wait is taken off the agent's dispatch loop,
    /// so the agent goes on handling other frames meanwhile.
    gate_set_config: Arc<AtomicBool>,
    /// Released to let a gated `session/set_config_option` reply proceed.
    set_config_gate: Arc<Notify>,
    /// When set, the `session/set_config_option` handler REJECTS with a JSON-RPC
    /// error (modeling an adapter without a structured effort knob). NON-FATAL.
    reject_set_config: Arc<AtomicBool>,
    /// Whether `session/new` advertises a model config option.
    advertise_model_config: Arc<AtomicBool>,
    /// Config id/current/options for the advertised model select.
    model_config_id: Arc<Mutex<String>>,
    model_config_current: Arc<Mutex<String>>,
    model_config_values: Arc<Mutex<Vec<String>>>,
    /// Whether `session/new` advertises an effort config option.
    advertise_effort_config: Arc<AtomicBool>,
    /// Config id/current/options for the advertised effort select.
    effort_config_id: Arc<Mutex<String>>,
    effort_config_current: Arc<Mutex<String>>,
    effort_config_values: Arc<Mutex<Vec<String>>>,
    /// Optional effort levels to advertise after a model config option is applied.
    refreshed_effort_values_after_model: Arc<Mutex<Option<Vec<String>>>>,
    /// When set, successful `session/set_config_option` returns no refreshed options.
    empty_config_response_on_set: Arc<AtomicBool>,
    /// Optional 1-based `session/set_config_option` call number to reject.
    reject_set_config_call: Arc<Mutex<Option<usize>>>,
    /// Error body used when rejecting `session/set_config_option`.
    set_config_error_body: Arc<Mutex<String>>,

    // ── Task 4 (session-cwd): record the cwd the client sent at session/new ─
    /// The `cwd` from the most recent `session/new` request (as a lossy string).
    /// Tests assert against this to verify `ensure_session` passed the correct
    /// cwd down to the wire (stashed SessionSpec.cwd vs static AcpConfig.cwd).
    new_session_cwd: Arc<Mutex<Option<std::path::PathBuf>>>,
    /// Exact serialized `session/new` request for bound-delivery assertions.
    new_session_request: Arc<Mutex<Option<serde_json::Value>>>,

    // ── session/close on release ──────────────────────────────────────────
    /// Whether `initialize` advertises `sessionCapabilities.close`. Off by
    /// default, so a release sends no `session/close` unless a test opts in.
    advertise_close: Arc<AtomicBool>,
    /// Agent session ids observed via `session/close` requests (in order).
    closes: Arc<Mutex<Vec<String>>>,
    /// `session/cancel` and `session/close` frames in arrival order, as
    /// `cancel:<id>` / `close:<id>`, so a test can assert their ordering.
    teardown_log: Arc<Mutex<Vec<String>>>,
    /// When set, `session/close` is answered with a JSON-RPC error.
    reject_close: Arc<AtomicBool>,
    /// When set, `session/close` is recorded but never answered.
    hang_close: Arc<AtomicBool>,

    // ── /rename at mint ───────────────────────────────────────────────────
    /// The method of every session request and `session/cancel`
    /// received, in arrival order.
    wire_log: Arc<Mutex<Vec<&'static str>>>,
    /// Every `session/prompt` received, in arrival order: the agent
    /// session id and the request's `prompt` array as it was sent.
    prompts: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    /// Fires every time a `/rename` prompt is recorded.
    rename_seen: Arc<Notify>,
    /// When set, a `/rename` prompt is answered with a JSON-RPC error.
    reject_rename: Arc<AtomicBool>,
    /// When set, a `/rename` prompt is recorded but never answered.
    hang_rename: Arc<AtomicBool>,
    /// Whether a `/rename` prompt waits on `rename_gate` before it is
    /// answered. The wait is taken off the agent's dispatch loop, so the
    /// agent goes on handling other frames meanwhile.
    gate_rename: Arc<AtomicBool>,
    /// Released to let a gated `/rename` proceed.
    rename_gate: Arc<Notify>,
    /// When set, the agent also emits an `agent_message_chunk` and a
    /// `usage_update` for the session before it answers a `/rename`,
    /// beside the `session_info_update` it always sends.
    rename_chatter: Arc<AtomicBool>,
    /// Fires once the agent is done with a `/rename`: its updates are
    /// sent, and its answer too unless it is one that never comes.
    rename_settled: Arc<Notify>,
    /// Whether `initialize` advertises `sessionCapabilities.title`.
    advertise_title: Arc<AtomicBool>,
    /// `(session_id, title)` pairs observed via `session/set_title`.
    set_titles: Arc<Mutex<Vec<(String, String)>>>,
    /// When set, `session/set_title` responds with an internal error.
    reject_set_title: Arc<AtomicBool>,
    /// When set, `session/set_title` parks the responder and never answers.
    hang_set_title: Arc<AtomicBool>,
}

impl Recorder {
    fn new(minted_id: &'static str) -> Self {
        Self {
            new_session_calls: Arc::new(AtomicUsize::new(0)),
            new_session_gate: Arc::new(Notify::new()),
            gate_new_session: Arc::new(AtomicBool::new(false)),
            new_session_started: Arc::new(Notify::new()),
            minted_id,
            unique_minted_ids: Arc::new(AtomicBool::new(false)),
            cancels: Arc::new(Mutex::new(Vec::new())),
            cancel_seen: Arc::new(Notify::new()),
            prompt_log: Arc::new(Mutex::new(Vec::new())),
            prompt_gate: Arc::new(Notify::new()),
            prompt_started: Arc::new(Notify::new()),
            gate_prompt: Arc::new(AtomicBool::new(false)),
            fail_prompt: Arc::new(AtomicBool::new(false)),
            prompt_error: Arc::new(Mutex::new(None)),
            prompt_updates: Arc::new(Mutex::new(Vec::new())),
            session_updates: Arc::new(Mutex::new(HashMap::new())),
            stop_reason: Arc::new(Mutex::new(StopReason::EndTurn)),
            terminal_usage: Arc::new(Mutex::new(None)),
            wait_cancel_before_respond: Arc::new(AtomicBool::new(false)),
            hang_after_cancel: Arc::new(AtomicBool::new(false)),
            cancel_arrived: Arc::new(Notify::new()),
            request_permission: Arc::new(AtomicBool::new(false)),
            permission_options: Arc::new(Mutex::new(Vec::new())),
            permission_tool_ids: Arc::new(Mutex::new(vec!["tool-1"])),
            permission_reply: Arc::new(Mutex::new(None)),
            permission_replied: Arc::new(Notify::new()),
            gate_turn_on_permission: Arc::new(AtomicBool::new(false)),
            permission_requested: Arc::new(Notify::new()),
            set_modes: Arc::new(Mutex::new(Vec::new())),
            set_mode_seen: Arc::new(Notify::new()),
            reject_set_mode: Arc::new(AtomicBool::new(false)),
            gate_set_mode: Arc::new(AtomicBool::new(false)),
            set_mode_gate: Arc::new(Notify::new()),
            set_models: Arc::new(Mutex::new(Vec::new())),
            set_model_seen: Arc::new(Notify::new()),
            reject_set_model: Arc::new(AtomicBool::new(false)),
            authenticates: Arc::new(Mutex::new(Vec::new())),
            reject_authenticate: Arc::new(AtomicBool::new(false)),
            auth_methods: Arc::new(Mutex::new(Vec::new())),
            session_modes: Arc::new(Mutex::new(None)),
            session_models: Arc::new(Mutex::new(None)),
            set_config_options: Arc::new(Mutex::new(Vec::new())),
            set_config_seen: Arc::new(Notify::new()),
            gate_set_config: Arc::new(AtomicBool::new(false)),
            set_config_gate: Arc::new(Notify::new()),
            reject_set_config: Arc::new(AtomicBool::new(false)),
            advertise_model_config: Arc::new(AtomicBool::new(true)),
            model_config_id: Arc::new(Mutex::new("model".to_string())),
            model_config_current: Arc::new(Mutex::new("default".to_string())),
            model_config_values: Arc::new(Mutex::new(vec![
                "default".to_string(),
                "m".to_string(),
                "a".to_string(),
                "b".to_string(),
                "gpt-x".to_string(),
                "haiku".to_string(),
            ])),
            advertise_effort_config: Arc::new(AtomicBool::new(true)),
            effort_config_id: Arc::new(Mutex::new("effort".to_string())),
            effort_config_current: Arc::new(Mutex::new("medium".to_string())),
            effort_config_values: Arc::new(Mutex::new(vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
            ])),
            refreshed_effort_values_after_model: Arc::new(Mutex::new(None)),
            empty_config_response_on_set: Arc::new(AtomicBool::new(false)),
            reject_set_config_call: Arc::new(Mutex::new(None)),
            set_config_error_body: Arc::new(Mutex::new("Invalid value for effort".to_string())),
            new_session_cwd: Arc::new(Mutex::new(None)),
            new_session_request: Arc::new(Mutex::new(None)),
            advertise_close: Arc::new(AtomicBool::new(false)),
            closes: Arc::new(Mutex::new(Vec::new())),
            teardown_log: Arc::new(Mutex::new(Vec::new())),
            reject_close: Arc::new(AtomicBool::new(false)),
            hang_close: Arc::new(AtomicBool::new(false)),
            wire_log: Arc::new(Mutex::new(Vec::new())),
            prompts: Arc::new(Mutex::new(Vec::new())),
            rename_seen: Arc::new(Notify::new()),
            reject_rename: Arc::new(AtomicBool::new(false)),
            hang_rename: Arc::new(AtomicBool::new(false)),
            gate_rename: Arc::new(AtomicBool::new(false)),
            rename_gate: Arc::new(Notify::new()),
            rename_chatter: Arc::new(AtomicBool::new(false)),
            rename_settled: Arc::new(Notify::new()),
            advertise_title: Arc::new(AtomicBool::new(false)),
            set_titles: Arc::new(Mutex::new(Vec::new())),
            reject_set_title: Arc::new(AtomicBool::new(false)),
            hang_set_title: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The text of a prompt that is one `/rename <name>` block, which the
    /// agent answers as the codex adapter does: locally, with no turn.
    fn rename_command(req: &PromptRequest) -> Option<&str> {
        match req.prompt.as_slice() {
            [ContentBlock::Text(block)] if block.text.starts_with("/rename ") => {
                Some(block.text.as_str())
            }
            _ => None,
        }
    }

    /// The `/rename` prompts received so far, as `(agent session id,
    /// prompt text)` in arrival order.
    async fn renames(&self) -> Vec<(String, String)> {
        self.prompts
            .lock()
            .await
            .iter()
            .filter_map(|(session, blocks)| {
                let text = blocks.get(0)?.get("text")?.as_str()?;
                text.starts_with("/rename ")
                    .then(|| (session.clone(), text.to_owned()))
            })
            .collect()
    }

    /// A recorder whose agent advertises `sessionCapabilities.close`.
    fn advertising_close(minted_id: &'static str) -> Self {
        let rec = Self::new(minted_id);
        rec.advertise_close.store(true, Ordering::SeqCst);
        rec
    }

    fn select_options(values: Vec<String>) -> Vec<SessionConfigSelectOption> {
        values
            .into_iter()
            .map(|value| SessionConfigSelectOption::new(value.clone(), value))
            .collect()
    }

    async fn advertised_config_options(&self) -> Vec<SessionConfigOption> {
        let mut options = Vec::new();

        if self.advertise_model_config.load(Ordering::SeqCst) {
            let id = self.model_config_id.lock().await.clone();
            let current = self.model_config_current.lock().await.clone();
            let values = self.model_config_values.lock().await.clone();
            options.push(
                SessionConfigOption::select(
                    id.clone(),
                    "Model".to_string(),
                    current,
                    Self::select_options(values),
                )
                .category(SessionConfigOptionCategory::Model),
            );
        }

        if self.advertise_effort_config.load(Ordering::SeqCst) {
            let id = self.effort_config_id.lock().await.clone();
            let current = self.effort_config_current.lock().await.clone();
            let values = self.effort_config_values.lock().await.clone();
            options.push(
                SessionConfigOption::select(
                    id.clone(),
                    "Effort".to_string(),
                    current,
                    Self::select_options(values),
                )
                .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }

        options
    }

    async fn advertise_session_models(&self, current: &str, values: &[&str]) {
        *self.session_models.lock().await = Some(SessionModelState::new(
            current,
            values.iter().map(|value| (*value).to_string()).collect(),
        ));
    }

    async fn refresh_session_model_current(&self, model_id: &str) {
        let mut guard = self.session_models.lock().await;
        if let Some(models) = guard.clone() {
            *guard = Some(models.with_current(model_id.to_string()));
        }
    }

    async fn refresh_config_current(&self, config_id: &str, value_id: &str) {
        let model_config_id = self.model_config_id.lock().await.clone();
        if config_id == model_config_id {
            *self.model_config_current.lock().await = value_id.to_string();
            if let Some(values) = self
                .refreshed_effort_values_after_model
                .lock()
                .await
                .clone()
            {
                *self.effort_config_values.lock().await = values;
            }
            return;
        }

        let effort_config_id = self.effort_config_id.lock().await.clone();
        if config_id == effort_config_id {
            *self.effort_config_current.lock().await = value_id.to_string();
        }
    }

    /// Script the `session/update`s this agent emits before responding.
    async fn set_updates(&self, updates: Vec<ScriptedUpdate>) {
        *self.prompt_updates.lock().await = updates;
    }

    /// Set the `StopReason` the prompt turn returns.
    async fn set_stop_reason(&self, sr: StopReason) {
        *self.stop_reason.lock().await = sr;
    }

    async fn set_terminal_usage(&self, total: u64, input: u64, output: u64) {
        *self.terminal_usage.lock().await = Some((total, input, output));
    }

    /// Arm the reverse `session/request_permission` path: the prompt turn will
    /// issue a permission request offering `options` and record the client's reply.
    async fn arm_permission(&self, options: Vec<PermissionOption>) {
        *self.permission_options.lock().await = options;
        self.request_permission.store(true, Ordering::SeqCst);
    }

    /// Advertise a single agent auth method with id `id` at `initialize`.
    async fn advertise_auth_method(&self, id: &'static str) {
        *self.auth_methods.lock().await = vec![AuthMethod::Agent(AuthMethodAgent::new(
            AuthMethodId::new(id),
            id,
        ))];
    }
}

/// Build the `[allow_once, reject_once]` option pair used by the permission
/// tests, with stable ids `"a"` / `"r"`.
fn allow_reject_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption::new(
            PermissionOptionId::new("a"),
            "Allow once",
            PermissionOptionKind::AllowOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new("r"),
            "Reject once",
            PermissionOptionKind::RejectOnce,
        ),
    ]
}

/// A `PolicyEngine` double that always DENIES (returns `PermissionDenied`),
/// so the deny-path option mapping can be asserted deterministically.
struct DenyPolicy;
impl PolicyEngine for DenyPolicy {
    fn decide(
        &self,
        _req: &PermissionRequest,
        _ctx: &SessionContext,
    ) -> Result<PermissionDecision, BridgeError> {
        Err(BridgeError::PermissionDenied)
    }
}

struct DeferPolicy;
impl PolicyEngine for DeferPolicy {
    fn decide(
        &self,
        _req: &PermissionRequest,
        _ctx: &SessionContext,
    ) -> Result<PermissionDecision, BridgeError> {
        Ok(PermissionDecision::Approve)
    }

    fn interactive_decide(
        &self,
        _req: &PermissionRequest,
        _ctx: &SessionContext,
    ) -> bridge_core::ports::PolicyOutcome {
        bridge_core::ports::PolicyOutcome::Defer
    }
}

fn spike_permission_request() -> RequestPermissionRequest {
    RequestPermissionRequest::new(
        AgentSessionId::new("agent-sess-perm"),
        ToolCallUpdate::new(
            ToolCallId::new("tool-1"),
            ToolCallUpdateFields::new()
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Pending)
                .title("create /tmp/x.txt")
                .raw_input(serde_json::json!({
                    "command": ["/bin/zsh", "-lc", "create /tmp/x.txt"],
                    "cwd": "/tmp",
                })),
        ),
        vec![
            PermissionOption::new(
                PermissionOptionId::new("approved"),
                "Yes, proceed",
                PermissionOptionKind::AllowOnce,
            ),
            PermissionOption::new(
                PermissionOptionId::new("approved-execpolicy-amendment"),
                "Yes, and remember this command pattern",
                PermissionOptionKind::AllowAlways,
            ),
            PermissionOption::new(
                PermissionOptionId::new("abort"),
                "No",
                PermissionOptionKind::RejectOnce,
            ),
        ],
    )
}

fn selected_option_id(outcome: &RequestPermissionOutcome) -> Option<&str> {
    match outcome {
        RequestPermissionOutcome::Selected(sel) => Some(sel.option_id.0.as_ref()),
        RequestPermissionOutcome::Cancelled => None,
        _ => None,
    }
}

fn policy_handle(policy: Arc<dyn PolicyEngine>) -> PolicyHandle {
    Arc::new(StdMutex::new(policy))
}

async fn wait_pending(
    reg: &Arc<bridge_core::permission::PermissionRegistry>,
    ctx: &bridge_core::ids::ContextId,
) -> bridge_core::permission::PendingPermissionView {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let pending = reg.pending(ctx);
            if let Some(view) = pending.into_iter().next() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("permission should be registered")
}

async fn defer_and_resolve(
    decision: bridge_core::domain::PermitDecision,
) -> RequestPermissionOutcome {
    let req = spike_permission_request();
    let meta = turn_meta("ctx-permit", 7, "op-permit");
    let key = bridge_core::permission::PermKey {
        context_id: meta.context_id.clone(),
        generation: meta.generation,
        op: meta.op.clone(),
        request_id: "tool-1".to_string(),
    };
    let reg = bridge_core::permission::PermissionRegistry::new();
    let policy = policy_handle(Arc::new(DeferPolicy));
    let reg_for_task = Arc::clone(&reg);
    let task = tokio::spawn(async move {
        AcpBackend::resolve_permission_outcome(
            &policy,
            Some(&reg_for_task),
            Some(meta),
            None,
            1_000,
            &req,
        )
        .await
    });

    let view = wait_pending(&reg, &key.context_id).await;
    assert_eq!(view.request_id, "tool-1");
    assert_eq!(view.tool_call_id, "tool-1");
    assert_eq!(view.generation, 7);
    assert_eq!(view.op, key.op);
    assert_eq!(view.title, "create /tmp/x.txt");
    assert_eq!(view.options.len(), 3);
    assert_eq!(view.options[0].option_id, "approved");
    assert_eq!(view.options[0].kind, "allow_once");
    assert!(view
        .raw_input
        .as_deref()
        .is_some_and(|raw| raw.contains("create /tmp/x.txt")));
    assert!(reg.resolve(
        &key,
        bridge_core::permission::PermissionResolution::Decided(decision)
    ));
    task.await.expect("resolver task should finish")
}

#[tokio::test]
async fn auto_decide_is_byte_identical_and_no_registry_entry() {
    let req = spike_permission_request();
    let reg = bridge_core::permission::PermissionRegistry::new();
    let ctx = bridge_core::ids::ContextId::parse("ctx-auto").unwrap();
    let policy = policy_handle(Arc::new(AutoApprovePolicy));

    let old = AcpBackend::decide_permission(&policy, &req);
    let resolved = AcpBackend::resolve_permission_outcome(
        &policy,
        Some(&reg),
        Some(turn_meta("ctx-auto", 1, "op-auto")),
        None,
        1_000,
        &req,
    )
    .await;

    assert_eq!(resolved, old);
    assert_eq!(selected_option_id(&resolved), Some("approved"));
    assert!(reg.pending(&ctx).is_empty());
}

#[tokio::test]
async fn defer_registers_then_approve_selects_allow() {
    let outcome =
        defer_and_resolve(bridge_core::domain::PermitDecision::Approve { option_id: None }).await;

    assert_eq!(selected_option_id(&outcome), Some("approved"));
}

#[tokio::test]
async fn approve_with_reject_option_id_does_not_invert() {
    let outcome = defer_and_resolve(bridge_core::domain::PermitDecision::Approve {
        option_id: Some("abort".into()),
    })
    .await;

    assert_eq!(selected_option_id(&outcome), Some("approved"));
}

#[tokio::test]
async fn defer_modify_selects_named_option() {
    let outcome = defer_and_resolve(bridge_core::domain::PermitDecision::Modify {
        option_id: "approved-execpolicy-amendment".to_string(),
        note: None,
    })
    .await;

    assert_eq!(
        selected_option_id(&outcome),
        Some("approved-execpolicy-amendment")
    );
}

#[tokio::test]
async fn defer_deny_and_policy_denied_select_same_reject() {
    let defer_outcome = defer_and_resolve(bridge_core::domain::PermitDecision::Deny {
        option_id: None,
        reason: None,
    })
    .await;

    let req = spike_permission_request();
    let denied_policy = policy_handle(Arc::new(DenyPolicy));
    let denied_outcome = AcpBackend::resolve_permission_outcome(
        &denied_policy,
        None,
        Some(turn_meta("ctx-deny", 1, "op-deny")),
        None,
        1_000,
        &req,
    )
    .await;

    assert_eq!(defer_outcome, denied_outcome);
    assert_eq!(selected_option_id(&defer_outcome), Some("abort"));
}

#[tokio::test]
async fn deny_with_allow_option_id_does_not_invert() {
    let outcome = defer_and_resolve(bridge_core::domain::PermitDecision::Deny {
        option_id: Some("approved".into()),
        reason: None,
    })
    .await;

    assert_eq!(selected_option_id(&outcome), Some("abort"));
}

#[tokio::test]
async fn cancel_then_late_permission_does_not_park() {
    let req = spike_permission_request();
    let meta = turn_meta("ctx-cancel-late", 5, "op-cancel-late");
    let ctx = meta.context_id.clone();
    let reg = bridge_core::permission::PermissionRegistry::new();
    let policy = policy_handle(Arc::new(DeferPolicy));
    let cancelled = Arc::new(AtomicBool::new(true));

    let outcome = tokio::time::timeout(
        Duration::from_millis(100),
        AcpBackend::resolve_permission_outcome(
            &policy,
            Some(&reg),
            Some(meta),
            Some(cancelled),
            120_000,
            &req,
        ),
    )
    .await
    .expect("cancelled route must not wait for permission timeout");

    assert_eq!(outcome, RequestPermissionOutcome::Cancelled);
    assert!(reg.pending(&ctx).is_empty());
}

#[tokio::test]
async fn defer_timeout_defaults_deny() {
    let req = spike_permission_request();
    let meta = turn_meta("ctx-timeout", 3, "op-timeout");
    let ctx = meta.context_id.clone();
    let reg = bridge_core::permission::PermissionRegistry::new();
    let policy = policy_handle(Arc::new(DeferPolicy));

    let outcome =
        AcpBackend::resolve_permission_outcome(&policy, Some(&reg), Some(meta), None, 30, &req)
            .await;

    assert_eq!(selected_option_id(&outcome), Some("abort"));
    assert!(reg.pending(&ctx).is_empty());
}

#[tokio::test]
async fn defer_without_turn_meta_default_denies() {
    let req = spike_permission_request();
    let reg = bridge_core::permission::PermissionRegistry::new();
    let ctx = bridge_core::ids::ContextId::parse("ctx-no-meta").unwrap();
    let policy = policy_handle(Arc::new(DeferPolicy));

    let outcome =
        AcpBackend::resolve_permission_outcome(&policy, Some(&reg), None, None, 1_000, &req).await;

    assert_eq!(selected_option_id(&outcome), Some("abort"));
    assert!(reg.pending(&ctx).is_empty());
}

/// Spawn the recording fake agent on `channel`, wired to `rec`'s shared state.
fn spawn_recording_agent(channel: Channel, rec: Recorder) {
    tokio::spawn(async move {
        let r_init = rec.clone();
        let r_auth = rec.clone();
        let r_new = rec.clone();
        let r_mode = rec.clone();
        let r_model = rec.clone();
        let r_config = rec.clone();
        let r_prompt = rec.clone();
        let r_cancel = rec.clone();
        let r_close = rec.clone();
        let r_title = rec.clone();
        let _ = Agent
                .v1()
                .name("recording-agent")
                .on_receive_request(
                    move |_req: InitializeRequest,
                          responder: agent_client_protocol::v1::Responder<InitializeResponse>,
                          _cx| {
                        let r = r_init.clone();
                        async move {
                            // Advertise the configured auth methods (default: none)
                            // so the backend's `authenticate` step can be exercised.
                            let methods = r.auth_methods.lock().await.clone();
                            let mut response =
                                InitializeResponse::new(ProtocolVersion::V1).auth_methods(methods);
                            let mut session_caps = SessionCapabilities::new();
                            let mut has_session_caps = false;
                            if r.advertise_close.load(Ordering::SeqCst) {
                                session_caps = session_caps.close(SessionCloseCapabilities::new());
                                has_session_caps = true;
                            }
                            if r.advertise_title.load(Ordering::SeqCst) {
                                session_caps = session_caps.title(
                                    agent_client_protocol::v1::schema::SessionTitleCapabilities::new(
                                    ),
                                );
                                has_session_caps = true;
                            }
                            if has_session_caps {
                                response = response.agent_capabilities(
                                    AgentCapabilities::new().session_capabilities(session_caps),
                                );
                            }
                            responder.respond(response)?;
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: SetSessionTitleRequest,
                          responder: agent_client_protocol::v1::Responder<
                        agent_client_protocol::v1::schema::SetSessionTitleResponse,
                    >,
                          cx: ConnectionTo<Client>| {
                        let r = r_title.clone();
                        async move {
                            r.wire_log.lock().await.push("session/set_title");
                            r.set_titles
                                .lock()
                                .await
                                .push((req.session_id.0.to_string(), req.title.clone()));
                            if r.hang_set_title.load(Ordering::SeqCst) {
                                cx.spawn(async move {
                                    std::future::pending::<()>().await;
                                    drop(responder);
                                    Ok(())
                                })?;
                            } else if r.reject_set_title.load(Ordering::SeqCst) {
                                responder.respond_with_internal_error("set_title rejected")?;
                            } else {
                                responder.respond(
                                    agent_client_protocol::v1::schema::SetSessionTitleResponse::new(
                                        req.title,
                                    ),
                                )?;
                            }
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                // Registered whether or not the capability is advertised, so a
                // `session/close` the backend should not have sent is still recorded.
                .on_receive_request(
                    move |req: CloseSessionRequest,
                          responder: agent_client_protocol::v1::Responder<CloseSessionResponse>,
                          cx: ConnectionTo<Client>| {
                        let r = r_close.clone();
                        async move {
                            let id = req.session_id.0.to_string();
                            r.teardown_log.lock().await.push(format!("close:{id}"));
                            r.closes.lock().await.push(id);
                            if r.hang_close.load(Ordering::SeqCst) {
                                // Park the responder on the connection's task set so it is neither
                                // answered nor dropped (dropping a v5 Responder sends -32603).
                                cx.spawn(async move {
                                    std::future::pending::<()>().await;
                                    drop(responder);
                                    Ok(())
                                })?;
                            } else if r.reject_close.load(Ordering::SeqCst) {
                                responder.respond_with_internal_error("close rejected")?;
                            } else {
                                responder.respond(CloseSessionResponse::new())?;
                            }
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: AuthenticateRequest,
                          responder: agent_client_protocol::v1::Responder<AuthenticateResponse>,
                          _cx| {
                        let r = r_auth.clone();
                        async move {
                            r.authenticates
                                .lock()
                                .await
                                .push(req.method_id.0.to_string());
                            if r.reject_authenticate.load(Ordering::SeqCst) {
                                responder.respond_with_internal_error("auth rejected")?;
                            } else {
                                responder.respond(AuthenticateResponse::new())?;
                            }
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: SetSessionModeRequest,
                          responder: agent_client_protocol::v1::Responder<SetSessionModeResponse>,
                          _cx| {
                        let r = r_mode.clone();
                        async move {
                            r.wire_log.lock().await.push("session/set_mode");
                            r.set_modes.lock().await.push(req.mode_id.0.to_string());
                            r.set_mode_seen.notify_one();
                            if r.gate_set_mode.load(Ordering::SeqCst) {
                                r.set_mode_gate.notified().await;
                            }
                            if r.reject_set_mode.load(Ordering::SeqCst) {
                                responder.respond_with_internal_error("unknown mode id")?;
                            } else {
                                responder.respond(SetSessionModeResponse::new())?;
                            }
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: SetSessionModelRequest,
                          responder: agent_client_protocol::v1::Responder<SetSessionModelResponse>,
                          _cx| {
                        let r = r_model.clone();
                        async move {
                            r.wire_log.lock().await.push("session/set_model");
                            r.set_models.lock().await.push(req.model_id.clone());
                            r.set_model_seen.notify_one();
                            if r.reject_set_model.load(Ordering::SeqCst) {
                                responder.respond_with_internal_error("unknown model id")?;
                            } else {
                                r.refresh_session_model_current(&req.model_id).await;
                                responder.respond(SetSessionModelResponse::new())?;
                            }
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: SetSessionConfigOptionRequest,
                          responder: agent_client_protocol::v1::Responder<
                        SetSessionConfigOptionResponse,
                    >,
                          cx: ConnectionTo<Client>| {
                        let r = r_config.clone();
                        async move {
                            r.wire_log
                                .lock()
                                .await
                                .push("session/set_config_option");
                            let value_str = match &req.value {
                                agent_client_protocol::v1::schema::SessionConfigOptionValue::ValueId { value } => {
                                    value.0.to_string()
                                }
                                agent_client_protocol::v1::schema::SessionConfigOptionValue::Boolean { value } => {
                                    value.to_string()
                                }
                                other => panic!("unexpected config option value: {other:?}"),
                            };
                            let call_number = {
                                let mut set_config_options = r.set_config_options.lock().await;
                                set_config_options
                                    .push((req.config_id.0.to_string(), value_str.clone()));
                                set_config_options.len()
                            };
                            r.set_config_seen.notify_one();
                            let gated = r.gate_set_config.load(Ordering::SeqCst);
                            let respond = async move {
                                if gated {
                                    r.set_config_gate.notified().await;
                                }
                                let reject_call = *r.reject_set_config_call.lock().await;
                                if r.reject_set_config.load(Ordering::SeqCst)
                                    || reject_call == Some(call_number)
                                {
                                    let body = r.set_config_error_body.lock().await.clone();
                                    responder.respond_with_internal_error(body)?;
                                } else {
                                    r.refresh_config_current(&req.config_id.0, &value_str)
                                        .await;
                                    let config_options =
                                        if r.empty_config_response_on_set.load(Ordering::SeqCst) {
                                            Vec::new()
                                        } else {
                                            r.advertised_config_options().await
                                        };
                                    responder.respond(SetSessionConfigOptionResponse::new(
                                        config_options,
                                    ))?;
                                }
                                Ok(())
                            };
                            if gated {
                                // Parking in the handler would park the
                                // dispatch loop, and with it every later frame.
                                cx.spawn(respond)?;
                                Ok(())
                            } else {
                                respond.await
                            }
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: ModelAwareNewSessionRequest,
                          responder: agent_client_protocol::v1::Responder<ModelAwareNewSessionResponse>,
                          _cx| {
                        let r = r_new.clone();
                        async move {
                            r.wire_log.lock().await.push("session/new");
                            let mint_sequence =
                                r.new_session_calls.fetch_add(1, Ordering::SeqCst) + 1;
                            *r.new_session_request.lock().await =
                                Some(serde_json::to_value(&req.0).expect("serialize session/new"));
                            // Record the cwd the client sent so Task-4 tests can
                            // assert the correct cwd reached the wire.
                            *r.new_session_cwd.lock().await = Some(req.0.cwd);
                            // Signal entry BEFORE awaiting the gate so a driver can
                            // deterministically know the mint is in flight (no sleep).
                            r.new_session_started.notify_one();
                            if r.gate_new_session.load(Ordering::SeqCst) {
                                // Hold the reply until the test opens the gate,
                                // widening the create/cancel + concurrency window.
                                r.new_session_gate.notified().await;
                            }
                            let modes = r.session_modes.lock().await.clone();
                            let models = r.session_models.lock().await.clone();
                            let minted_id = if r.unique_minted_ids.load(Ordering::SeqCst) {
                                format!("{}-{mint_sequence}", r.minted_id)
                            } else {
                                r.minted_id.to_string()
                            };
                            responder.respond(
                                ModelAwareNewSessionResponse::new(AgentSessionId::new(minted_id))
                                    .modes(modes)
                                    .models(models)
                                    .config_options(r.advertised_config_options().await),
                            )?;
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    move |req: UsageAwarePromptRequest,
                          responder: agent_client_protocol::v1::Responder<UsageAwarePromptResponse>,
                          cx: ConnectionTo<Client>| {
                        let req = req.0;
                        let r = r_prompt.clone();
                        async move {
                            r.wire_log.lock().await.push("session/prompt");
                            r.prompts.lock().await.push((
                                req.session_id.0.to_string(),
                                serde_json::to_value(&req.prompt).expect("serialize prompt"),
                            ));
                            if let Some(command) = Recorder::rename_command(&req) {
                                // The adapter's slash command, not a turn: it is
                                // answered locally and leaves `prompt_log` alone.
                                // Off the dispatch loop, so that a gated or
                                // unanswered rename parks nothing else.
                                let title = command["/rename ".len()..].to_owned();
                                let sid = req.session_id.clone();
                                let cx2 = cx.clone();
                                r.rename_seen.notify_one();
                                cx.spawn(async move {
                                    if r.gate_rename.load(Ordering::SeqCst) {
                                        r.rename_gate.notified().await;
                                    }
                                    let mut updates = vec![SessionUpdate::SessionInfoUpdate(
                                        SessionInfoUpdate::new().title(title),
                                    )];
                                    if r.rename_chatter.load(Ordering::SeqCst) {
                                        updates.push(SessionUpdate::AgentMessageChunk(
                                            ContentChunk::new(ContentBlock::Text(
                                                TextContent::new("rename chatter"),
                                            )),
                                        ));
                                        updates.push(SessionUpdate::UsageUpdate(
                                            agent_client_protocol::v1::schema::UsageUpdate::new(
                                                7, 70,
                                            ),
                                        ));
                                    }
                                    for update in updates {
                                        cx2.send_notification(SessionNotification::new(
                                            sid.clone(),
                                            update,
                                        ))?;
                                    }
                                    if r.hang_rename.load(Ordering::SeqCst) {
                                        // Park the responder on this connection task so the
                                        // request stays unanswered (dropping a v5 Responder
                                        // auto-sends -32603). Notify settled before parking.
                                        r.rename_settled.notify_one();
                                        std::future::pending::<()>().await;
                                        drop(responder);
                                        return Ok(());
                                    } else if r.reject_rename.load(Ordering::SeqCst) {
                                        responder.respond_with_internal_error("rename rejected")?;
                                    } else {
                                        responder.respond(UsageAwarePromptResponse::new(
                                            StopReason::EndTurn,
                                        ))?;
                                    }
                                    r.rename_settled.notify_one();
                                    Ok(())
                                })?;
                                return Ok(());
                            }
                            r.prompt_log.lock().await.push("start");
                            r.prompt_started.notify_one();

                            // Offload the WHOLE turn body (update emission + optional
                            // reverse permission request + gate-wait + response) to a
                            // spawned task via `cx.spawn`, then RETURN from the handler
                            // immediately. REQUIRED: SDK request handlers run inside the
                            // dispatch loop and block all further message processing
                            // while awaiting — so a handler that parked (on a gate, or
                            // on the client's reply to a reverse permission request)
                            // would prevent the agent from dispatching incoming messages
                            // (the cancel, the permission reply). Spawning frees the loop.
                            let r2 = r.clone();
                            let sid = req.session_id.clone();
                            let cx2 = cx.clone();
                            cx.spawn(async move {
                                // Helper: emit the scripted `session/update`s (the
                                // streaming fan-in the backend routes). `cx2` is the
                                // agent's connection to the client; a `SessionNotification`
                                // is the wire `session/update`.
                                let emit_updates = || async {
                                    let scripted =
                                        r2.session_updates.lock().await.get(&*sid.0).cloned();
                                    let updates = match scripted {
                                        Some(updates) => updates,
                                        None => r2.prompt_updates.lock().await.clone(),
                                    };
                                    for u in updates {
                                        let update = match u {
                                            ScriptedUpdate::Text(t) => {
                                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                                    ContentBlock::Text(TextContent::new(t)),
                                                ))
                                            }
                                            ScriptedUpdate::Thought(t) => {
                                                SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                                                    ContentBlock::Text(TextContent::new(t)),
                                                ))
                                            }
                                            ScriptedUpdate::Delay(delay) => {
                                                tokio::time::sleep(delay).await;
                                                continue;
                                            }
                                            ScriptedUpdate::Plan => SessionUpdate::Plan(
                                                agent_client_protocol::v1::schema::Plan::new(
                                                    vec![],
                                                ),
                                            ),
                                            ScriptedUpdate::ToolCall => SessionUpdate::ToolCall(
                                                ToolCall::new("tool-1", "read file")
                                                    .kind(ToolKind::Read),
                                            ),
                                            ScriptedUpdate::Usage(used, size) => {
                                                SessionUpdate::UsageUpdate(
                                                    agent_client_protocol::v1::schema::UsageUpdate::new(
                                                        used, size,
                                                    ),
                                                )
                                            }
                                            ScriptedUpdate::UsageCost(used, size, cost) => {
                                                SessionUpdate::UsageUpdate(
                                                    agent_client_protocol::v1::schema::UsageUpdate::new(
                                                        used, size,
                                                    )
                                                    .cost(cost.map(|(amount, currency)| {
                                                        agent_client_protocol::v1::schema::Cost::new(
                                                            amount, currency,
                                                        )
                                                    })),
                                                )
                                            }
                                            ScriptedUpdate::OpenTool(id, status) => {
                                                SessionUpdate::ToolCall(
                                                    ToolCall::new(id, "cargo test")
                                                        .kind(ToolKind::Execute)
                                                        .status(status),
                                                )
                                            }
                                            ScriptedUpdate::ToolStatus(id, status) => {
                                                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                                    id,
                                                    ToolCallUpdateFields::new().status(status),
                                                ))
                                            }
                                            ScriptedUpdate::Hang => std::future::pending().await,
                                        };
                                        cx2.send_notification(SessionNotification::new(
                                            sid.clone(),
                                            update,
                                        ))?;
                                    }
                                    Ok::<(), agent_client_protocol::Error>(())
                                };

                                // Whether the rest of the turn (chunks + response) is
                                // gated on the reverse permission reply.
                                let gate_on_perm = r2.request_permission.load(Ordering::SeqCst)
                                    && r2.gate_turn_on_permission.load(Ordering::SeqCst);

                                // If NOT gating on the permission, emit the chunks now
                                // (preserves the original "stream then respond" order).
                                if !gate_on_perm {
                                    emit_updates().await?;
                                }

                                // Optionally issue a reverse `session/request_permission`
                                // BACK to the client mid-turn and record its reply. This
                                // is the bidirectional-peer path the backend's handler
                                // answers. We send the request and `block_task().await`
                                // the reply — which can ONLY arrive if the client's
                                // permission handler did not stall the client's loop.
                                if r2.request_permission.load(Ordering::SeqCst) {
                                    r2.permission_requested.notify_one();
                                    let options = r2.permission_options.lock().await.clone();
                                    let tool_ids = r2.permission_tool_ids.lock().await.clone();
                                    // Every request is in flight at once; the reply recorded
                                    // is the first request's.
                                    let replies: Vec<RequestPermissionResponse> =
                                        futures::future::try_join_all(tool_ids.into_iter().map(
                                            |tool_id| {
                                                cx2.send_request(RequestPermissionRequest::new(
                                                    sid.clone(),
                                                    ToolCallUpdate::new(
                                                        ToolCallId::new(tool_id),
                                                        ToolCallUpdateFields::default(),
                                                    ),
                                                    options.clone(),
                                                ))
                                                .block_task()
                                            },
                                        ))
                                        .await?;
                                    let resp = replies
                                        .into_iter()
                                        .next()
                                        .expect("at least one scripted permission request");
                                    let recorded = match resp.outcome {
                                        RequestPermissionOutcome::Selected(sel) => {
                                            Some(sel.option_id.0.to_string())
                                        }
                                        RequestPermissionOutcome::Cancelled => None,
                                        _ => None,
                                    };
                                    *r2.permission_reply.lock().await = Some(recorded);
                                    r2.permission_replied.notify_one();
                                }

                                // If gating on the permission, NOW emit the remaining
                                // chunks (after the reply) — so a stalled client loop
                                // would prevent them (and the response) from ever arriving.
                                if gate_on_perm {
                                    emit_updates().await?;
                                }

                                // Optionally hold the turn open until released, so a
                                // second concurrent turn — if the lock failed — would
                                // interleave and be caught by the ordering log.
                                if r2.gate_prompt.load(Ordering::SeqCst) {
                                    r2.prompt_gate.notified().await;
                                }
                                // Optionally WAIT for `session/cancel` before ending
                                // the turn (agent only ends once it sees the cancel).
                                // `notify_one` holds a permit if the cancel already
                                // arrived, so this is race-safe for the single cancel
                                // these tests send.
                                if r2.wait_cancel_before_respond.load(Ordering::SeqCst) {
                                    r2.cancel_arrived.notified().await;
                                    // Optionally HANG forever after observing the
                                    // cancel (agent ignores it): backend must escalate.
                                    if r2.hang_after_cancel.load(Ordering::SeqCst) {
                                        std::future::pending::<()>().await;
                                    }
                                }
                                // Optionally FAIL the turn: respond with a JSON-RPC
                                // error so the client's `send_request` returns `Err`,
                                // exercising the transport/agent-error path. Logged as
                                // "fail" (not "end") so a test can distinguish.
                                if r2.fail_prompt.load(Ordering::SeqCst) {
                                    r2.prompt_log.lock().await.push("fail");
                                    if let Some(error) = r2.prompt_error.lock().await.clone() {
                                        responder.respond_with_error(error)?;
                                    } else {
                                        responder.respond_with_internal_error(
                                            "agent failed the turn",
                                        )?;
                                    }
                                    return Ok(());
                                }
                                r2.prompt_log.lock().await.push("end");
                                let sr = *r2.stop_reason.lock().await;
                                let mut response = UsageAwarePromptResponse::new(sr);
                                if let Some((total, input, output)) =
                                    *r2.terminal_usage.lock().await
                                {
                                    response = response.usage(
                                        Usage::new(total).input_tokens(input).output_tokens(output),
                                    );
                                }
                                responder.respond(response)?;
                                Ok(())
                            })?;
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_notification(
                    move |notif: CancelNotification, _cx| {
                        let r = r_cancel.clone();
                        async move {
                            let id = notif.session_id.0.to_string();
                            r.wire_log.lock().await.push("session/cancel");
                            r.teardown_log.lock().await.push(format!("cancel:{id}"));
                            r.cancels.lock().await.push(id);
                            r.cancel_seen.notify_one();
                            r.cancel_arrived.notify_one();
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_to(channel)
                .await;
    });
}

/// Build a backend connected to a fresh recording agent; returns both.
async fn connect_recording(rec: Recorder) -> AcpBackend {
    connect_recording_with(rec, test_config()).await
}

/// Like [`connect_recording`] but with a caller-supplied config (e.g. a short
/// `cancel_grace` so the hung-agent escalation can be asserted deterministically).
async fn connect_recording_with(rec: Recorder, config: AcpConfig) -> AcpBackend {
    let (client_side, agent_side) = Channel::duplex();
    spawn_recording_agent(agent_side, rec);
    AcpBackend::connect(client_side, config)
        .await
        .expect("initialize handshake succeeds against recording agent")
}

async fn connect_recording_observed_with(
    rec: Recorder,
    config: AcpConfig,
    observer: Arc<dyn DiagnosticObserver>,
) -> Result<AcpBackend, BridgeError> {
    let (client_side, agent_side) = Channel::duplex();
    spawn_recording_agent(agent_side, rec);
    AcpBackend::connect_observed(client_side, config, observer).await
}

fn spawn_session_rejecting_agent(
    channel: Channel,
    message: &'static str,
) -> Arc<Mutex<Option<PathBuf>>> {
    let recorded_cwd = Arc::new(Mutex::new(None));
    let recorded_cwd_for_agent = Arc::clone(&recorded_cwd);
    tokio::spawn(async move {
        let _ = Agent
            .v1()
            .name("session-rejecting-agent")
            .on_receive_request(
                move |_req: InitializeRequest,
                      responder: agent_client_protocol::v1::Responder<InitializeResponse>,
                      _cx| async move {
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(AgentCapabilities::default()),
                    )?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |req: NewSessionRequest,
                      responder: agent_client_protocol::v1::Responder<
                    agent_client_protocol::v1::schema::NewSessionResponse,
                >,
                      _cx| {
                    let recorded_cwd = Arc::clone(&recorded_cwd_for_agent);
                    async move {
                        *recorded_cwd.lock().await = Some(req.cwd);
                        responder.respond_with_internal_error(message)?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(channel)
            .await;
    });
    recorded_cwd
}

fn bkey(s: &str) -> SessionId {
    SessionId::parse(s).unwrap()
}

fn test_trace_dispatch(bytes: Arc<StdMutex<Vec<u8>>>) -> tracing::Dispatch {
    // tracing-core caches each callsite's interest process-wide. While exactly one dispatcher
    // is registered, a callsite's interest comes from whichever thread hits it first, so a
    // parallel test without a subscriber that emits the same event first (a turn whose start
    // records also detach, say) caches `never` for it, and this dispatcher never sees it. A
    // second dispatcher, registered before it and live for the whole process, makes every
    // later registration consult all live dispatchers, this one included.
    static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
            .with_writer(TraceCapture(bytes))
            .finish(),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn forced_process_owner_attach_failures_log_distinct_actual_owner_fingerprints() {
    let backend = connect_recording(Recorder::new("agent-owner-attach")).await;
    backend
        .fail_process_owner_attach
        .store(true, Ordering::SeqCst);
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);
    let first = bkey("bridge-owner-attach-a");
    let second = bkey("bridge-owner-attach-b");
    let first_fingerprint = AcpTraceEvent::owner_key_fingerprint(first.as_str());
    let second_fingerprint = AcpTraceEvent::owner_key_fingerprint(second.as_str());
    assert_ne!(first_fingerprint, second_fingerprint);

    assert!(backend.session_entry(&first).await.is_err());
    assert!(backend.session_entry(&second).await.is_err());

    assert!(
        backend.sessions.lock().await.is_empty(),
        "failed owner attach must block admission"
    );
    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(output.contains("acp.process_flight_owner_attach_failed"));
    assert!(output.contains(&format!("owner_key_fingerprint={first_fingerprint}")));
    assert!(output.contains(&format!("owner_key_fingerprint={second_fingerprint}")));
}

#[tokio::test(flavor = "current_thread")]
async fn forced_process_owner_detach_failure_is_logged_after_cleanup() {
    let backend = connect_recording(Recorder::new("agent-owner-detach")).await;
    let session = bkey("bridge-owner-detach");
    backend.session_entry(&session).await.unwrap();
    backend
        .fail_process_owner_detach
        .store(true, Ordering::SeqCst);
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);

    let result = backend.release_session_result(&session).await;

    assert!(result.is_err(), "failed owner detach must fail release");
    assert!(
        backend.sessions.lock().await.is_empty(),
        "cleanup still runs"
    );
    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(output.contains("acp.process_flight_owner_detach_failed"));
    let fingerprint = AcpTraceEvent::owner_key_fingerprint(session.as_str());
    assert!(output.contains(&format!("owner_key_fingerprint={fingerprint}")));
}

#[tokio::test(flavor = "current_thread")]
async fn poisoned_process_owner_locks_are_logged_for_attach_and_detach() {
    let attach_backend = connect_recording(Recorder::new("agent-owner-poison-a")).await;
    let attach_slot = Arc::clone(&attach_backend.supervised);
    assert!(std::thread::spawn(move || {
        let _guard = attach_slot.lock().unwrap();
        panic!("poison supervised attach lock");
    })
    .join()
    .is_err());
    let attach_bytes = Arc::new(StdMutex::new(Vec::new()));
    let attach_dispatch = test_trace_dispatch(attach_bytes.clone());
    let _attach_trace = tracing::dispatcher::set_default(&attach_dispatch);
    assert!(attach_backend
        .session_entry(&bkey("bridge-owner-poison-a"))
        .await
        .is_err());
    let attach_output = String::from_utf8(attach_bytes.lock().unwrap().clone()).unwrap();
    assert!(attach_output.contains("acp.process_flight_owner_attach_failed"));
    let attach_fingerprint = AcpTraceEvent::owner_key_fingerprint("bridge-owner-poison-a");
    assert!(attach_output.contains(&format!("owner_key_fingerprint={attach_fingerprint}")));
    assert!(attach_output.contains("supervised_lock_poisoned=true"));
    drop(_attach_trace);

    let detach_backend = connect_recording(Recorder::new("agent-owner-poison-d")).await;
    let detach_session = bkey("bridge-owner-poison-d");
    detach_backend.session_entry(&detach_session).await.unwrap();
    let detach_slot = Arc::clone(&detach_backend.supervised);
    assert!(std::thread::spawn(move || {
        let _guard = detach_slot.lock().unwrap();
        panic!("poison supervised detach lock");
    })
    .join()
    .is_err());
    let detach_bytes = Arc::new(StdMutex::new(Vec::new()));
    let detach_dispatch = test_trace_dispatch(detach_bytes.clone());
    let _detach_trace = tracing::dispatcher::set_default(&detach_dispatch);
    assert!(detach_backend
        .release_session_result(&detach_session)
        .await
        .is_err());
    let detach_output = String::from_utf8(detach_bytes.lock().unwrap().clone()).unwrap();
    assert!(detach_output.contains("acp.process_flight_owner_detach_failed"));
    let detach_fingerprint = AcpTraceEvent::owner_key_fingerprint(detach_session.as_str());
    assert!(detach_output.contains(&format!("owner_key_fingerprint={detach_fingerprint}")));
    assert!(detach_output.contains("supervised_lock_poisoned=true"));
}

#[tokio::test]
async fn production_attempt_route_hands_exact_bound_flight_to_v3_spawn() {
    struct TestDir(std::path::PathBuf);

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let attempt_id = bridge_core::ids::AttemptId::mint().unwrap();
    let root =
        TestDir(std::env::temp_dir().join(format!("a2a-acp-v3-route-{}", attempt_id.as_str())));
    std::fs::create_dir(&root.0).unwrap();
    let journal = Arc::new(
        bridge_core::retained_resource_flight::FileResourceFlightJournal::open(&root.0, 512)
            .unwrap(),
    );
    let attempt = Arc::new(DurableProcessFlightAttemptV3::new(
        attempt_id,
        journal.clone(),
    ));
    let owner = ResourceFlightOwnerV1::new(
        NodeId::parse("acp-attempt-route").unwrap(),
        "attempt-route-owner",
    )
    .unwrap();

    let mut config = test_config();
    config.process_flight_route_v3 = Some(AcpProcessFlightRouteV3::new(
        Arc::clone(&attempt),
        "attempt-route-generation",
        owner,
    ));
    let result = AcpBackend::spawn("/definitely/missing-a2a-acp-v3-route", &[], config).await;

    assert!(
        result.is_err(),
        "missing executable is the deterministic stop"
    );
    let journal_paths: Vec<_> = std::fs::read_dir(&root.0)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("jsonl"))
        .collect();
    assert_eq!(journal_paths.len(), 1, "one exact flight reached spawn");
    let flight_id = bridge_core::resource_flight::ResourceFlightIdV1::parse(
        journal_paths[0]
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
    )
    .unwrap();
    let rows = bridge_core::retained_resource_flight::ResourceFlightJournal::records(
        journal.as_ref(),
        &flight_id,
    )
    .unwrap();
    assert!(rows.iter().any(|row| matches!(
        row.event,
        bridge_core::retained_resource_flight::ResourceFlightJournalEventV1::ProcessBindingFailed {
            stage: bridge_core::retained_resource_flight::ProcessBindingStageV1::Spawn,
            pid: None,
        }
    )));
    assert!(rows.iter().any(|row| matches!(
        &row.event,
        bridge_core::retained_resource_flight::ResourceFlightJournalEventV1::Settled {
            result: ResourceActionResultV1 {
                disposition: ResourceActionDispositionV1::Failed,
                ..
            }
        }
    )));
}

fn assert_agent_failure(
    error: &BridgeError,
    phase: DiagnosticPhase,
    class: DiagnosticFailureClass,
    accepted: bool,
) -> &FailureDiagnostic {
    let BridgeError::AgentFailure { diagnostic } = error else {
        panic!("expected structured agent failure, got {error:?}");
    };
    assert_eq!(diagnostic.failed_phase(), phase);
    assert_eq!(diagnostic.class(), class);
    assert_eq!(diagnostic.prompt_may_have_been_accepted(), accepted);
    diagnostic
}

fn turn_meta(ctx: &str, generation: u64, op: &str) -> bridge_core::permission::TurnMeta {
    bridge_core::permission::TurnMeta {
        context_id: bridge_core::ids::ContextId::parse(ctx).unwrap(),
        generation,
        op: bridge_core::ids::OperationId::parse(op).unwrap(),
        turn_id: bridge_core::ids::TurnId::parse(format!("turn_{generation:032x}")).unwrap(),
        requested_mode: HarvestSanitizationMode::Off,
        prefix_attestation_request: bridge_core::attestation::PrefixAttestationRequest::Disabled,
        liveness: Default::default(),
    }
}

#[tokio::test]
async fn observed_auth_paths_round_trip_typed_evidence() {
    let cases = [
        ("pre_authenticated", true, Some("chat-gpt"), None),
        ("configured_method", false, Some("oauth"), Some("oauth")),
        ("selected_advertised_method", false, Some("oauth"), None),
        ("no_methods_advertised", false, None, None),
    ];

    for (expected_kind, pre_authenticated, advertised, configured) in cases {
        let rec = Recorder::new("agent-sess-AUTH-EVIDENCE");
        if let Some(method) = advertised {
            rec.advertise_auth_method(method).await;
        }
        let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
        let config = AcpConfig {
            pre_authenticated,
            auth_method: configured.map(str::to_owned),
            ..test_config()
        };
        let backend = connect_recording_observed_with(rec, config, observer.clone())
            .await
            .unwrap_or_else(|error| panic!("{expected_kind} connect failed: {error:?}"));
        drop(backend);

        let auth_terminal = observer
            .snapshot()
            .await
            .into_iter()
            .find(|event| {
                event.transition().phase() == DiagnosticPhase::Authenticate
                    && event.transition().status() != PhaseStatus::Started
            })
            .expect("authenticate terminal transition");
        let json = serde_json::to_value(&auth_terminal).unwrap();
        assert_eq!(json["transition"]["auth"]["kind"], expected_kind);
        let round_trip: bridge_core::diagnostics::DiagnosticEvent =
            serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, auth_terminal);
    }
}

#[tokio::test]
async fn observed_session_creation_failure_stays_in_session_phase() {
    let (client_side, agent_side) = Channel::duplex();
    spawn_session_rejecting_agent(agent_side, "session creation rejected");
    let backend = AcpBackend::connect(client_side, test_config())
        .await
        .unwrap();
    let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
    let error = match backend
        .prompt_with_observers(
            &bkey("bridge-SESSION-REJECT"),
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("rejected session/new must fail before prompt"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::SessionCreate,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert!(diagnostic
        .causes()
        .last()
        .is_some_and(|cause| cause.contains("session creation rejected")));
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
    assert!(events
        .iter()
        .all(|event| event.transition().phase() == DiagnosticPhase::SessionCreate));
}

#[tokio::test]
async fn lifecycle_failure_redacts_bridge_known_credential_from_sdk_cause() {
    const SECRET: &str = "bridge-known-lifecycle-credential";
    const ERROR: &str = "session creation rejected with bridge-known-lifecycle-credential";
    let (client_side, agent_side) = Channel::duplex();
    spawn_session_rejecting_agent(agent_side, ERROR);
    let config = AcpConfig {
        diagnostic_redactor: DiagnosticRedactor::new([SECRET]),
        ..test_config()
    };
    let backend = AcpBackend::connect(client_side, config).await.unwrap();
    let error = match backend.prompt(&bkey("bridge-SESSION-REDACT"), vec![]).await {
        Err(error) => error,
        Ok(_) => panic!("rejected session/new must fail"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::SessionCreate,
        DiagnosticFailureClass::Transport,
        false,
    );
    let rendered = serde_json::to_string(diagnostic).unwrap();
    assert!(!rendered.contains(SECRET));
    assert!(rendered.contains("REDACTED KNOWN SECRET"));
}

#[tokio::test]
async fn lifecycle_failure_redacts_mcp_secret_expanded_with_session_cwd() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    const EFFECTIVE: &str = "alpha/srv/requestomega";
    const ERROR: &str = "session creation rejected with alpha/srv/requestomega";
    let (client_side, agent_side) = Channel::duplex();
    spawn_session_rejecting_agent(agent_side, ERROR);
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let backend = AcpBackend::connect(client_side, config).await.unwrap();
    let session = bkey("bridge-SESSION-CWD-REDACT");
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/request").unwrap()),
            },
        )
        .await
        .unwrap();

    let error = match backend.prompt(&session, vec![]).await {
        Err(error) => error,
        Ok(_) => panic!("rejected session/new must fail"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::SessionCreate,
        DiagnosticFailureClass::Transport,
        false,
    );
    let rendered = serde_json::to_string(diagnostic).unwrap();
    assert!(!rendered.contains(EFFECTIVE));
    assert!(rendered.contains("REDACTED KNOWN SECRET"));
}

#[tokio::test]
async fn mint_inputs_and_redactor_share_one_session_config_snapshot() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    const EFFECTIVE_A: &str = "alpha/srv/aomega";
    const ERROR_A: &str = "session creation rejected with alpha/srv/aomega";
    let (client_side, agent_side) = Channel::duplex();
    let recorded_cwd = spawn_session_rejecting_agent(agent_side, ERROR_A);
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let backend = AcpBackend::connect(client_side, config).await.unwrap();
    let session = bkey("bridge-SESSION-SNAPSHOT-REDACT");
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/a").unwrap()),
            },
        )
        .await
        .unwrap();
    let snapshot = backend.session_config_snapshot(&session).unwrap();
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/b").unwrap()),
            },
        )
        .await
        .unwrap();

    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let entry = backend.session_entry(&session).await.unwrap();
    let error = backend
        .ensure_session_observed_with_snapshot(&session, &entry, observer, snapshot)
        .await
        .expect_err("the fake agent rejects session/new");
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::SessionCreate,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert_eq!(
        recorded_cwd.lock().await.as_deref(),
        Some(std::path::Path::new("/srv/a"))
    );
    let rendered = serde_json::to_string(diagnostic).unwrap();
    assert!(!rendered.contains(EFFECTIVE_A));
    assert!(rendered.contains("REDACTED KNOWN SECRET"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_inner_keeps_snapshot_atomic_across_config_replacement() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    const EFFECTIVE_A: &str = "alpha/srv/prompt-aomega";
    const ERROR_A: &str = "session creation rejected with alpha/srv/prompt-aomega";
    let (client_side, agent_side) = Channel::duplex();
    let recorded_cwd = spawn_session_rejecting_agent(agent_side, ERROR_A);
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let backend = AcpBackend::connect(client_side, config).await.unwrap();
    let session = bkey("bridge-PROMPT-SNAPSHOT-REDACT");
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/prompt-a").unwrap()),
            },
        )
        .await
        .unwrap();
    let snapshot_entered = Arc::new(std::sync::Barrier::new(2));
    let release_snapshot = Arc::new(std::sync::Barrier::new(2));
    *backend.prompt_snapshot_hook.lock().unwrap() = Some(Arc::new({
        let snapshot_entered = Arc::clone(&snapshot_entered);
        let release_snapshot = Arc::clone(&release_snapshot);
        move || {
            snapshot_entered.wait();
            release_snapshot.wait();
        }
    }));
    let backend = Arc::new(backend);
    let backend_for_prompt = Arc::clone(&backend);
    let session_for_prompt = session.clone();
    let prompt =
        tokio::spawn(async move { backend_for_prompt.prompt(&session_for_prompt, vec![]).await });
    snapshot_entered.wait();
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/prompt-b").unwrap()),
            },
        )
        .await
        .unwrap();
    release_snapshot.wait();

    let error = match prompt.await.unwrap() {
        Err(error) => error,
        Ok(_) => panic!("the fake agent rejects session/new"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::SessionCreate,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert_eq!(
        recorded_cwd.lock().await.as_deref(),
        Some(std::path::Path::new("/srv/prompt-a"))
    );
    let rendered = serde_json::to_string(diagnostic).unwrap();
    assert!(!rendered.contains(EFFECTIVE_A));
    assert!(rendered.contains("REDACTED KNOWN SECRET"));
}

#[tokio::test]
async fn teardown_redactor_keeps_minted_cwd_after_config_replacement() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    const MINTED_SECRET: &str = "alpha/srv/mintedomega";
    let rec = Recorder::new("agent-sess-TEARDOWN-REDACT");
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let backend = connect_recording_with(rec, config).await;
    let session = bkey("bridge-TEARDOWN-REDACT");
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/minted").unwrap()),
            },
        )
        .await
        .unwrap();
    backend.ensure_session(&session).await.unwrap();
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/replacement").unwrap()),
            },
        )
        .await
        .unwrap();

    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let lifecycle = backend.operation_lifecycle(&session, observer).await;
    lifecycle
        .record(
            DiagnosticPhase::Teardown,
            PhaseStatus::Started,
            None,
            Some("acp.teardown.test"),
            None,
        )
        .await
        .unwrap();
    let error = lifecycle
        .failure(
            DiagnosticPhase::Teardown,
            None,
            DiagnosticFailureClass::Transport,
            FailureDisposition::Fatal,
            "acp.teardown.test_failure",
            "ACP teardown test failure",
            Some(format!("agent echoed {MINTED_SECRET}")),
            false,
            None,
            None,
            None,
        )
        .await;
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Teardown,
        DiagnosticFailureClass::Transport,
        false,
    );
    let rendered = serde_json::to_string(diagnostic).unwrap();
    assert!(!rendered.contains(MINTED_SECRET));
    assert!(rendered.contains("REDACTED KNOWN SECRET"));
}

#[tokio::test]
async fn teardown_redactor_covers_active_attempt_after_config_replacement() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    const ACTIVE_SECRET: &str = "alpha/srv/activeomega";
    let rec = Recorder::new("agent-sess-ACTIVE-REDACT");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let backend = Arc::new(connect_recording_with(rec.clone(), config).await);
    let session = bkey("bridge-ACTIVE-REDACT");
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/active").unwrap()),
            },
        )
        .await
        .unwrap();
    let backend_for_mint = Arc::clone(&backend);
    let session_for_mint = session.clone();
    let mint =
        tokio::spawn(async move { backend_for_mint.ensure_session(&session_for_mint).await });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must hold the active attempted cwd");
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/replacement").unwrap()),
            },
        )
        .await
        .unwrap();

    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let lifecycle = backend.operation_lifecycle(&session, observer).await;
    lifecycle
        .record(
            DiagnosticPhase::Teardown,
            PhaseStatus::Started,
            None,
            Some("acp.teardown.test"),
            None,
        )
        .await
        .unwrap();
    let error = lifecycle
        .failure(
            DiagnosticPhase::Teardown,
            None,
            DiagnosticFailureClass::Transport,
            FailureDisposition::Fatal,
            "acp.teardown.test_failure",
            "ACP teardown test failure",
            Some(format!("agent echoed {ACTIVE_SECRET}")),
            false,
            None,
            None,
            None,
        )
        .await;
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Teardown,
        DiagnosticFailureClass::Transport,
        false,
    );
    let rendered = serde_json::to_string(diagnostic).unwrap();
    assert!(!rendered.contains(ACTIVE_SECRET));
    rec.new_session_gate.notify_waiters();
    mint.await.unwrap().unwrap();
    let entry = backend.session_entry(&session).await.unwrap();
    assert!(entry.active_mint_cwd.lock().unwrap().is_none());
}

#[tokio::test]
async fn session_mint_updates_process_redactor_before_request_and_preserves_live_cwds() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    const FIRST_SECRET: &str = "alpha/srv/process-aomega";
    const SECOND_SECRET: &str = "alpha/srv/process-bomega";
    let rec = Recorder::new("agent-sess-PROCESS-REDACTOR");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let mut backend = connect_recording_with(rec.clone(), config).await;
    let stderr_ring = ProcessStderrRing::default();
    backend.stderr_ring = Some(stderr_ring.clone());
    let backend = Arc::new(backend);

    let first = bkey("bridge-PROCESS-REDACTOR-A");
    backend
        .configure_session(
            &first,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/process-a").unwrap()),
            },
        )
        .await
        .unwrap();
    let backend_for_first = Arc::clone(&backend);
    let first_for_mint = first.clone();
    let first_mint =
        tokio::spawn(async move { backend_for_first.ensure_session(&first_for_mint).await });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("first session/new must observe its process redactor");
    assert!(
        format!("{stderr_ring:?}").contains("known_value_count: 2"),
        "raw template plus first effective cwd must be installed before session/new"
    );
    assert!(
        !backend
            .diagnostic_redactor_for_cwds(&["/srv/process-a".to_owned()])
            .sanitize_stderr_line(FIRST_SECRET, 1024)
            .contains(FIRST_SECRET),
        "the installed effective-cwd value must sanitize the exact delivered credential"
    );
    rec.new_session_gate.notify_waiters();
    first_mint.await.unwrap().unwrap();

    let second = bkey("bridge-PROCESS-REDACTOR-B");
    backend
        .configure_session(
            &second,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/process-b").unwrap()),
            },
        )
        .await
        .unwrap();
    let backend_for_second = Arc::clone(&backend);
    let second_for_mint = second.clone();
    let second_mint =
        tokio::spawn(async move { backend_for_second.ensure_session(&second_for_mint).await });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("second session/new must observe the union redactor");
    assert!(
        format!("{stderr_ring:?}").contains("known_value_count: 3"),
        "raw template plus both live effective cwd values must remain installed"
    );
    let union_redactor = backend
        .diagnostic_redactor_for_cwds(&["/srv/process-a".to_owned(), "/srv/process-b".to_owned()]);
    assert!(
        !union_redactor
            .sanitize_stderr_line(FIRST_SECRET, 1024)
            .contains(FIRST_SECRET),
        "installing the second cwd must not drop the first live credential"
    );
    assert!(
        !union_redactor
            .sanitize_stderr_line(SECOND_SECRET, 1024)
            .contains(SECOND_SECRET),
        "the second effective-cwd credential must also be sanitized"
    );
    rec.new_session_gate.notify_waiters();
    second_mint.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_while_process_redactor_lock_is_contended_clears_active_cwd() {
    let rec = Recorder::new("agent-sess-PROCESS-REDACTOR-CANCEL");
    let mut backend = connect_recording(rec.clone()).await;
    backend.stderr_ring = Some(ProcessStderrRing::default());
    let key = bkey("bridge-PROCESS-REDACTOR-CANCEL");
    let entry = backend.session_entry(&key).await.unwrap();

    let before_redactor = Arc::new(std::sync::Barrier::new(2));
    let release_redactor = Arc::new(std::sync::Barrier::new(2));
    *backend.before_process_redactor_hook.lock().unwrap() = Some(Arc::new({
        let before_redactor = Arc::clone(&before_redactor);
        let release_redactor = Arc::clone(&release_redactor);
        move || {
            before_redactor.wait();
            release_redactor.wait();
        }
    }));
    let backend = Arc::new(backend);
    let backend_for_mint = Arc::clone(&backend);
    let key_for_mint = key.clone();
    let mint = tokio::spawn(async move { backend_for_mint.ensure_session(&key_for_mint).await });

    before_redactor.wait();
    let sessions_guard = backend.sessions.lock().await;
    release_redactor.wait();
    tokio::task::yield_now().await;
    assert!(
        entry.active_mint_cwd.lock().unwrap().is_some(),
        "attempt cwd must be published while redactor installation waits"
    );

    mint.abort();
    let cancelled = tokio::time::timeout(Duration::from_secs(2), mint)
        .await
        .expect("cancelled pre-initializer future must stop promptly")
        .expect_err("aborted pre-initializer future must not succeed");
    assert!(cancelled.is_cancelled());
    assert!(
        entry.active_mint_cwd.lock().unwrap().is_none(),
        "guard created at publication must clear cwd without acquiring the sessions lock"
    );
    drop(sessions_guard);
    assert!(entry.agent_id.get().is_none());
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn failed_credential_bearing_mint_makes_process_metadata_only_across_next_mint() {
    const TEMPLATE: &str = "alpha{cwd}omega";
    let rec = Recorder::new("agent-sess-PROCESS-METADATA-ONLY");
    let config = AcpConfig {
        mcp: vec![bridge_core::mcp::McpServerSpec {
            name: "secret-server".to_owned(),
            command: "secret-server".to_owned(),
            args: Vec::new(),
            env: vec![("TOKEN".to_owned(), TEMPLATE.to_owned().into())],
        }],
        diagnostic_redactor: DiagnosticRedactor::new([TEMPLATE]),
        ..test_config()
    };
    let mut backend = connect_recording_with(rec.clone(), config).await;
    let stderr_ring = ProcessStderrRing::default();
    backend.stderr_ring = Some(stderr_ring.clone());

    let failed = bkey("bridge-PROCESS-METADATA-FAILED");
    backend
        .configure_session(
            &failed,
            &SessionSpec {
                config: EffectiveConfig {
                    model: Some("not-advertised".to_owned()),
                    ..EffectiveConfig::default()
                },
                cwd: Some(SessionCwd::parse("/srv/failed-delivery").unwrap()),
            },
        )
        .await
        .unwrap();
    backend
        .ensure_session(&failed)
        .await
        .expect_err("model rejection after session/new must fail the mint");
    assert!(
        stderr_ring.is_metadata_only(),
        "an uncertain failed credential delivery must disable retained process text"
    );

    let next = bkey("bridge-PROCESS-METADATA-NEXT");
    backend
        .configure_session(
            &next,
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: Some(SessionCwd::parse("/srv/next-delivery").unwrap()),
            },
        )
        .await
        .unwrap();
    backend.ensure_session(&next).await.unwrap();
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 2);
    assert!(
        stderr_ring.is_metadata_only(),
        "a later live-session redactor replacement must not re-enable process text"
    );
}

#[tokio::test]
async fn releasing_minted_session_makes_process_stderr_metadata_only() {
    let rec = Recorder::new("agent-sess-RELEASE-METADATA-ONLY");
    let mut backend = connect_recording(rec).await;
    let stderr_ring = ProcessStderrRing::default();
    backend.stderr_ring = Some(stderr_ring.clone());
    let session = bkey("bridge-RELEASE-METADATA-ONLY");
    backend.ensure_session(&session).await.unwrap();
    assert!(!stderr_ring.is_metadata_only());

    backend.release_session_result(&session).await.unwrap();
    assert!(
        stderr_ring.is_metadata_only(),
        "removing bridge ownership must fail closed against late session stderr"
    );
}

#[tokio::test]
async fn failed_mint_attempt_cwd_is_cleared_before_retry() {
    let (client_side, agent_side) = Channel::duplex();
    let recorded_cwd = spawn_session_rejecting_agent(agent_side, "session creation rejected");
    let backend = AcpBackend::connect(client_side, test_config())
        .await
        .unwrap();
    let session = bkey("bridge-FAILED-MINT-CWD");
    let entry = backend.session_entry(&session).await.unwrap();
    for cwd in ["/srv/failed-a", "/srv/failed-b"] {
        backend
            .configure_session(
                &session,
                &SessionSpec {
                    config: EffectiveConfig::default(),
                    cwd: Some(SessionCwd::parse(cwd).unwrap()),
                },
            )
            .await
            .unwrap();
        assert!(backend.ensure_session(&session).await.is_err());
        assert!(
            entry.active_mint_cwd.lock().unwrap().is_none(),
            "a failed attempt must not retain its cwd"
        );
    }
    assert_eq!(
        recorded_cwd.lock().await.as_deref(),
        Some(std::path::Path::new("/srv/failed-b"))
    );
}

#[tokio::test]
async fn short_known_credential_cannot_collide_with_static_lifecycle_codes() {
    let rec = Recorder::new("agent-sess-SHORT-CREDENTIAL");
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let backend = connect_recording_observed_with(
        rec,
        AcpConfig {
            diagnostic_redactor: DiagnosticRedactor::new(["a"]),
            ..test_config()
        },
        observer.clone(),
    )
    .await
    .expect("a short known value must not invalidate bridge-owned static codes");

    let auth_skip = observer
        .snapshot()
        .await
        .into_iter()
        .find(|event| {
            event.transition().phase() == DiagnosticPhase::Authenticate
                && event.transition().status() == PhaseStatus::Skipped
        })
        .expect("authenticate skip transition");
    assert_eq!(
        auth_skip.transition().code().map(|code| code.as_str()),
        Some("acp.auth.no_methods_advertised")
    );
    drop(backend);
}

#[tokio::test]
async fn observed_model_rejection_fails_config_before_prompt() {
    let rec = Recorder::new("agent-sess-MODEL-DIAG");
    let config = AcpConfig {
        agent_id: "recorder".to_string(),
        model: Some("missing-model".to_string()),
        ..test_config()
    };
    let backend = connect_recording_with(rec.clone(), config).await;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let error = match backend
        .prompt_with_observers(
            &bkey("bridge-MODEL-DIAG"),
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("unadvertised model must fail before a prompt stream exists"),
    };
    let BridgeError::AgentFailure { diagnostic } = error else {
        panic!("model rejection must be structured, got {error:?}");
    };
    assert_eq!(diagnostic.failed_phase(), DiagnosticPhase::ConfigApply);
    assert_eq!(diagnostic.class(), DiagnosticFailureClass::Model);
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(!diagnostic.prompt_may_have_been_accepted());
    assert!(observer.snapshot().await.iter().all(|event| {
        !matches!(
            event.transition().phase(),
            DiagnosticPhase::PromptStart
                | DiagnosticPhase::PromptStream
                | DiagnosticPhase::PromptFinish
        )
    }));
    assert!(rec.prompt_log.lock().await.is_empty());
}

#[tokio::test]
async fn observed_prompt_sdk_failure_is_post_barrier_fatal() {
    let rec = Recorder::new("agent-sess-PROMPT-DIAG");
    rec.fail_prompt.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec).await;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-PROMPT-DIAG"),
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
        .unwrap();
    let error = match stream.next().await {
        Some(Err(error)) => error,
        other => panic!("prompt SDK failure must be terminal, got {other:?}"),
    };
    let BridgeError::AgentFailure { diagnostic } = &error else {
        panic!("prompt SDK failure must be structured, got {error:?}");
    };
    assert_eq!(diagnostic.failed_phase(), DiagnosticPhase::PromptStream);
    assert_eq!(diagnostic.class(), DiagnosticFailureClass::Unknown);
    assert_eq!(diagnostic.code().as_str(), "upstream.unknown");
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(diagnostic.prompt_may_have_been_accepted());
    assert_eq!(diagnostic.causes(), &["Internal error"]);
    assert!(
        diagnostic
            .causes()
            .iter()
            .all(|cause| !cause.contains("agent failed the turn")),
        "arbitrary JSON-RPC data prose is not diagnostic evidence"
    );
    assert!(
        !error.is_transient(),
        "E6 must not replay post-barrier work"
    );

    let events = observer.snapshot().await;
    let stream_events: Vec<_> = events
        .iter()
        .filter(|event| event.transition().phase() == DiagnosticPhase::PromptStream)
        .collect();
    assert_eq!(stream_events.len(), 2);
    assert_eq!(stream_events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(stream_events[1].transition().status(), PhaseStatus::Failed);
    assert!(events
        .iter()
        .all(|event| event.transition().phase() != DiagnosticPhase::PromptFinish));
}

#[test]
fn raw_acp_json_rejects_duplicate_members_before_sdk_value_collapse() {
    let duplicate = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"limited","data":{"retry_after_ms":1,"retry_after_ms":2}}}"#;
    assert!(
            validate_unique_acp_json_line(duplicate.to_string()).is_err(),
            "the raw line boundary must reject duplicate object members before serde_json::Value keeps only the last value"
        );

    let distinct_paths = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"limited","data":{"retry_after_ms":1,"error":{"retry_after_ms":1}}}}"#;
    assert_eq!(
        validate_unique_acp_json_line(distinct_paths.to_string()).unwrap(),
        distinct_paths
    );
}

#[tokio::test]
async fn observed_prompt_structured_rate_limit_preserves_bounded_hints() {
    let rec = Recorder::new("agent-sess-PROMPT-LIMIT");
    rec.fail_prompt.store(true, Ordering::SeqCst);
    let reset_at_ms = diagnostic_timestamp_ms() + 60_000;
    *rec.prompt_error.lock().await = Some(
        AcpError::new(-32_099, "opaque provider rejection").data(serde_json::json!({
            "code": "rate_limit_error",
            "retry_after_ms": 1234,
            "reset_at_ms": reset_at_ms
        })),
    );
    let backend = connect_recording(rec).await;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-PROMPT-LIMIT"),
            vec![],
            BackendObservers::diagnostic_only(observer),
        )
        .await
        .unwrap();

    let error = stream.next().await.unwrap().unwrap_err();
    let BridgeError::AgentFailure { diagnostic } = &error else {
        panic!("structured rate limit must remain an AgentFailure");
    };
    assert_eq!(diagnostic.class(), DiagnosticFailureClass::RateLimited);
    assert_eq!(diagnostic.code().as_str(), "upstream.rate_limited");
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(diagnostic.prompt_may_have_been_accepted());
    let serialized = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(serialized["retry_after_ms"], 1234);
    assert_eq!(serialized["reset_at_ms"], reset_at_ms);
    assert!(!error.is_transient());
    assert!(!diagnostic.class().is_container_fallback_class());
}

#[test]
fn opencode_adapter_identity_is_independent_of_model() {
    assert!(is_opencode_adapter("/resolved/bin/opencode"));
    assert!(is_opencode_adapter("opencode"));
    assert!(!is_opencode_adapter("/resolved/bin/codex-acp"));
    assert!(!is_opencode_adapter("opencode-wrapper"));
}

#[tokio::test]
async fn prompt_region_classification_requires_inner_adapter_model_and_unstructured_error() {
    for (command, model, error, expected) in [
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(-32_099, "This Go model requires Global regions"),
            DiagnosticFailureClass::RegionRestricted,
        ),
        (
            "/resolved/codex-acp",
            "opencode-go/kimi-k3",
            AcpError::new(-32_099, "This Go model requires Global regions"),
            DiagnosticFailureClass::Unknown,
        ),
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(
                ErrorCode::AUTH_REQUIRED.value(),
                "This Go model requires Global regions",
            ),
            DiagnosticFailureClass::Authentication,
        ),
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(-32_099, "This Go model requires Global regions")
                .data(serde_json::json!({"code":"rate_limit_error"})),
            DiagnosticFailureClass::RateLimited,
        ),
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(-32_099, "This Go model requires Global regions")
                .data(serde_json::json!({"code":"rate_limit_error", "type":"invalid_api_key"})),
            DiagnosticFailureClass::Unknown,
        ),
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(-32_099, "This Go model requires Global regions")
                .data(serde_json::json!({})),
            DiagnosticFailureClass::Unknown,
        ),
        (
            "/resolved/opencode",
            "other-model",
            AcpError::new(-32_099, "This Go model requires Global regions"),
            DiagnosticFailureClass::Unknown,
        ),
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(-32_099, "This Go model requires global regions"),
            DiagnosticFailureClass::Unknown,
        ),
        (
            "/resolved/opencode",
            "opencode-go/kimi-k3",
            AcpError::new(
                ErrorCode::INVALID_PARAMS.value(),
                "This Go model requires Global regions",
            ),
            DiagnosticFailureClass::Unknown,
        ),
    ] {
        let rec = Recorder::new("agent-sess-REGION");
        rec.fail_prompt.store(true, Ordering::SeqCst);
        *rec.model_config_values.lock().await = vec!["default".into(), model.into()];
        *rec.prompt_error.lock().await = Some(error);
        let backend = connect_recording_with(
            rec,
            AcpConfig {
                // The recorder has no process. Supply the same configured
                // inner executable that production preserves when a
                // sandbox composes an outer runtime program.
                adapter_command: Some(command.into()),
                model: Some(model.into()),
                ..test_config()
            },
        )
        .await;
        let mut stream = backend
            .prompt(&bkey("bridge-REGION"), vec![])
            .await
            .unwrap();
        let BridgeError::AgentFailure { diagnostic } = stream.next().await.unwrap().unwrap_err()
        else {
            panic!("prompt failure must retain a diagnostic");
        };
        assert_eq!(diagnostic.class(), expected, "{command} {model}");
        if expected == DiagnosticFailureClass::RegionRestricted {
            assert_eq!(diagnostic.code().as_str(), "upstream.region_restricted");
        }
    }
}

#[tokio::test]
async fn observed_prompt_prose_only_usage_limit_remains_unknown() {
    let rec = Recorder::new("agent-sess-PROMPT-PROSE");
    rec.fail_prompt.store(true, Ordering::SeqCst);
    *rec.prompt_error.lock().await = Some(AcpError::new(
        -32_099,
        "usage limit reached; retry after an hour",
    ));
    let backend = connect_recording(rec).await;
    let mut stream = backend
        .prompt(&bkey("bridge-PROMPT-PROSE"), vec![])
        .await
        .unwrap();

    let error = stream.next().await.unwrap().unwrap_err();
    let BridgeError::AgentFailure { diagnostic } = error else {
        panic!("prose-only rejection must remain a structured AgentFailure");
    };
    assert_eq!(diagnostic.class(), DiagnosticFailureClass::Unknown);
    assert_eq!(diagnostic.code().as_str(), "upstream.unknown");
}

#[tokio::test]
async fn prompt_failure_uses_attempt_cursor_and_persists_stderr_metadata_only() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut process = OwnedProcessTreeV1::spawn(
            "/bin/sh",
            &[
                "-c",
                "echo old-process-line 1>&2; echo READY; read _; echo new-unlabeled-secret 1>&2; sleep 30",
            ],
            None,
        )
        .unwrap();
    let ring = process.stderr_ring();
    let stdout = process.child_mut().stdout.take().unwrap();
    let mut stdout = BufReader::new(stdout).lines();
    assert_eq!(stdout.next_line().await.unwrap().as_deref(), Some("READY"));
    for _ in 0..100 {
        if ring.metadata_since(ring.origin()).line_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let rec = Recorder::new("agent-sess-STDERR-DIAG");
    rec.fail_prompt.store(true, Ordering::SeqCst);
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let mut backend = connect_recording(rec.clone()).await;
    backend.stderr_ring = Some(ring.clone());
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-STDERR-DIAG"),
            vec![],
            BackendObservers::diagnostic_only(observer),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt reaches gated fake agent");

    process
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"continue\n")
        .await
        .unwrap();
    for _ in 0..100 {
        if ring.metadata_since(ring.origin()).line_count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    rec.prompt_gate.notify_one();

    let error = match stream.next().await {
        Some(Err(error)) => error,
        other => panic!("gated prompt must fail, got {other:?}"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStream,
        DiagnosticFailureClass::Unknown,
        true,
    );
    let json = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(json["stderr_observed"], true);
    assert_eq!(json["stderr_line_count"], 1, "old line excluded by cursor");
    assert_eq!(json["stderr_scope"], "process");
    assert!(
        json.get("stderr_tail").is_none(),
        "text is disabled by default"
    );
    let encoded = serde_json::to_string(&json).unwrap();
    assert!(!encoded.contains("old-process-line"));
    assert!(!encoded.contains("new-unlabeled-secret"));
}

#[tokio::test]
async fn prompt_failure_includes_bounded_redacted_stderr_only_for_opted_in_observer() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const KNOWN_SECRET: &str = "r2c-known-secret-value";
    const ENCODED_SECRET: &str = "cjJjLWtub3duLXNlY3JldC12YWx1ZQ==";
    const TRANSFORMED_LINE: &str = "encoded-secret=cjJjLWtub3duLXNlY3JldC12YWx1ZQ==";

    let mut process = OwnedProcessTreeV1::spawn_with_stderr_redactor(
            "/bin/sh",
            &[
                "-c",
                "echo READY; read _; echo encoded-secret=cjJjLWtub3duLXNlY3JldC12YWx1ZQ== 1>&2; sleep 30",
            ],
            None,
            DiagnosticRedactor::new([KNOWN_SECRET]),
        )
        .unwrap();
    let ring = process.stderr_ring();
    let stdout = process.child_mut().stdout.take().unwrap();
    let mut stdout = BufReader::new(stdout).lines();
    assert_eq!(stdout.next_line().await.unwrap().as_deref(), Some("READY"));

    let rec = Recorder::new("agent-sess-STDERR-OPT-IN");
    rec.fail_prompt.store(true, Ordering::SeqCst);
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let mut backend = connect_recording(rec.clone()).await;
    backend.stderr_ring = Some(ring.clone());
    let observer = Arc::new(
        InMemoryDiagnosticObserver::new(32)
            .unwrap()
            .with_redacted_stderr(true),
    );
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-STDERR-OPT-IN"),
            vec![],
            BackendObservers::diagnostic_only(observer),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt reaches gated fake agent");

    process
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"continue\n")
        .await
        .unwrap();
    for _ in 0..100 {
        if ring.metadata_since(ring.origin()).line_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    rec.prompt_gate.notify_one();

    let error = match stream.next().await {
        Some(Err(error)) => error,
        other => panic!("gated prompt must fail, got {other:?}"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStream,
        DiagnosticFailureClass::Unknown,
        true,
    );
    let json = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(json["stderr_observed"], true);
    assert_eq!(json["stderr_line_count"], 1);
    assert_eq!(json["stderr_scope"], "process");
    assert_eq!(json["stderr_redaction"], "best_effort");
    assert_eq!(json["stderr_tail"], serde_json::json!([TRANSFORMED_LINE]));
    let encoded = serde_json::to_string(&json).unwrap();
    assert!(!encoded.contains(KNOWN_SECRET));
    assert!(encoded.contains(ENCODED_SECRET));
}

#[tokio::test]
async fn pre_prompt_config_failure_includes_available_process_stderr_metadata() {
    use tokio::io::AsyncWriteExt;

    let mut process = OwnedProcessTreeV1::spawn(
        "/bin/sh",
        &["-c", "read _; echo preprompt-process-secret 1>&2; sleep 30"],
        None,
    )
    .unwrap();
    let ring = process.stderr_ring();

    let rec = Recorder::new("agent-sess-PREPROMPT-STDERR");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    rec.reject_set_mode.store(true, Ordering::SeqCst);
    let mut backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            mode: Some("review".to_string()),
            ..test_config()
        },
    )
    .await;
    backend.stderr_ring = Some(ring.clone());
    let backend = Arc::new(backend);
    let backend_for_prompt = Arc::clone(&backend);
    let prompt = tokio::spawn(async move {
        backend_for_prompt
            .prompt(&bkey("bridge-PREPROMPT-STDERR"), vec![])
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be in flight");

    process
        .child_mut()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"continue\n")
        .await
        .unwrap();
    for _ in 0..100 {
        if ring.metadata_since(ring.origin()).line_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    rec.new_session_gate.notify_waiters();

    let error = match prompt.await.unwrap() {
        Err(error) => error,
        Ok(_) => panic!("rejected mode must fail before prompt dispatch"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::ConfigApply,
        DiagnosticFailureClass::Model,
        false,
    );
    let json = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(json["stderr_observed"], true);
    assert_eq!(json["stderr_line_count"], 1);
    assert_eq!(json["stderr_scope"], "process");
    assert!(json.get("stderr_tail").is_none());
    assert!(!serde_json::to_string(&json)
        .unwrap()
        .contains("preprompt-process-secret"));
}

#[tokio::test]
async fn observed_success_emits_complete_prompt_grammar_without_stderr() {
    let rec = Recorder::new("agent-sess-PROMPT-OK-DIAG");
    let backend = connect_recording(rec).await;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-PROMPT-OK-DIAG"),
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
        .unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn"
    ));
    assert!(stream.next().await.is_none());

    let events = observer.snapshot().await;
    for phase in [
        DiagnosticPhase::SessionCreate,
        DiagnosticPhase::ConfigApply,
        DiagnosticPhase::PromptStart,
        DiagnosticPhase::PromptStream,
        DiagnosticPhase::PromptFinish,
    ] {
        let statuses: Vec<_> = events
            .iter()
            .filter(|event| event.transition().phase() == phase)
            .map(|event| event.transition().status())
            .collect();
        assert_eq!(statuses.len(), 2, "{phase:?} has one start and terminal");
        assert_eq!(statuses[0], PhaseStatus::Started);
        assert!(matches!(
            statuses[1],
            PhaseStatus::Completed | PhaseStatus::Skipped
        ));
        assert!(events
            .iter()
            .filter_map(|event| event.failure())
            .all(|failure| failure.stderr_tail().is_none()));
    }
}

#[tokio::test]
async fn negotiated_terminal_capability_is_declared_before_binding_lookup() {
    let rec = Recorder::new("agent-sess-TERMINAL-DECLARATION");
    let mut backend = connect_recording(rec).await;
    backend.terminal_evidence_capability = EvidenceCapability::V1;
    let evidence = Arc::new(DeclarationGatedEvidence::new(terminal_binding()));
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-TERMINAL-DECLARATION"),
            vec![],
            BackendObservers::diagnostic_only(Arc::new(
                InMemoryDiagnosticObserver::new(32).unwrap(),
            ))
            .with_attempt_telemetry(
                Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder),
                evidence.clone(),
            ),
        )
        .await
        .unwrap();
    while stream.next().await.is_some() {}

    assert!(evidence.declared.load(Ordering::SeqCst));
    assert_eq!(evidence.capability(), EvidenceCapability::V1);
    assert!(evidence.binding().is_some());
}

#[tokio::test]
async fn synchronous_prompt_construction_failure_has_started_transition() {
    let rec = Recorder::new("agent-sess-PROMPT-SYNC-FAIL");
    let backend = connect_recording(rec).await;
    let key = bkey("bridge-PROMPT-SYNC-FAIL");
    backend.ensure_session(&key).await.unwrap();
    let registry = Arc::clone(backend.updates().unwrap());
    let _ = std::thread::spawn(move || {
        let _guard = registry.lock().unwrap();
        panic!("poison prompt routing registry for deterministic construction failure");
    })
    .join();

    let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
    let error = match backend
        .prompt_with_observers(
            &key,
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("poisoned prompt registry must fail synchronously"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::Unknown,
        false,
    );
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    let prompt_events: Vec<_> = observer
        .snapshot()
        .await
        .into_iter()
        .filter(|event| event.transition().phase() == DiagnosticPhase::PromptStart)
        .collect();
    assert_eq!(prompt_events.len(), 2);
    assert_eq!(prompt_events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(prompt_events[1].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn synchronous_missing_connection_is_pre_dispatch_and_not_accepted() {
    let backend = AcpBackend {
        opencode_adapter: false,
        conn: None,
        supervised: Arc::new(StdMutex::new(None)),
        stderr_ring: None,
        config: Some(test_config()),
        container_reap: None,
        reaped: Arc::new(AtomicBool::new(false)),
        unavailable: Arc::new(AtomicBool::new(false)),
        dispatch_gate: Arc::new(StdMutex::new(())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        session_catalogs: Arc::new(StdMutex::new(HashMap::new())),
        delivered_redaction_values: Arc::new(StdMutex::new(HashSet::new())),
        session_cfg: Arc::new(StdMutex::new(HashMap::new())),
        pending_turn_meta: StdMutex::new(HashMap::new()),
        pending_turn_liveness: StdMutex::new(HashMap::new()),
        prefix_attestation_capability: PrefixAttestationCapability::default(),
        terminal_evidence_capability: EvidenceCapability::Unsupported,
        policy: Arc::new(StdMutex::new(
            Arc::new(AutoApprovePolicy) as Arc<dyn PolicyEngine>
        )),
        permission_registry: Arc::new(StdMutex::new(None)),
        perm_timeout_ms: Arc::new(AtomicU64::new(120_000)),
        prompt_snapshot_hook: StdMutex::new(None),
        prompt_entry_hook: StdMutex::new(None),
        before_process_redactor_hook: StdMutex::new(None),
        fail_deferred_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_process_owner_attach: Arc::new(AtomicBool::new(false)),
        fail_process_owner_detach: Arc::new(AtomicBool::new(false)),
    };
    let key = bkey("bridge-MISSING-CONNECTION");
    backend
        .session_entry(&key)
        .await
        .unwrap()
        .agent_id
        .set(AgentSessionId::new("agent-sess-MISSING-CONNECTION"))
        .expect("test pre-mints the session without a connection");
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

    let error = match backend
        .prompt_with_observers(&key, vec![], BackendObservers::diagnostic_only(observer))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a missing connection must fail before SDK request installation"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.prompt_start.connection_unavailable"
    );
}

#[tokio::test]
async fn completed_prompt_does_not_retain_operation_observer() {
    let rec = Recorder::new("agent-sess-PROMPT-WEAK");
    let backend = connect_recording(rec).await;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let observer_dyn: Arc<dyn DiagnosticObserver> = observer.clone();
    let weak = Arc::downgrade(&observer_dyn);
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-PROMPT-WEAK"),
            vec![],
            BackendObservers::diagnostic_only(observer_dyn),
        )
        .await
        .unwrap();
    while stream.next().await.is_some() {}
    drop(stream);
    drop(observer);
    tokio::task::yield_now().await;
    assert!(
        weak.upgrade().is_none(),
        "cached backend and completed stream must release the prompt observer"
    );
    drop(backend);
}

#[tokio::test]
async fn cancel_during_slow_completion_observer_does_not_kill_healthy_connection() {
    let rec = Recorder::new("agent-sess-SLOW-COMPLETION");
    let backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: Duration::from_millis(50),
            ..test_config()
        },
    )
    .await;
    let key = bkey("bridge-SLOW-COMPLETION");
    backend.ensure_session(&key).await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let observer = Arc::new(BlockOnRecord {
        count: AtomicU64::new(0),
        block_at: 8,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let mut stream = backend
        .prompt_with_observers(&key, vec![], BackendObservers::diagnostic_only(observer))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("prompt must reach its completion transition");

    let agent_id = backend
        .session_entry(&key)
        .await
        .unwrap()
        .agent_id
        .get()
        .cloned()
        .unwrap();
    assert!(
        backend
            .updates()
            .unwrap()
            .lock()
            .unwrap()
            .get(&agent_id)
            .is_none(),
        "agent work is terminal before completion persistence blocks"
    );
    backend.cancel(&key).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !backend.unavailable.load(Ordering::SeqCst),
        "a held diagnostics lock without a live prompt route must not kill the connection"
    );

    release.notify_one();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("completion observer release must finish the stream"),
        Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn"
    ));
}

#[tokio::test]
async fn cancel_failure_after_route_removal_keeps_operation_acceptance() {
    let rec = Recorder::new("agent-sess-SLOW-COMPLETION-CANCEL-FAIL");
    let backend = connect_recording(rec).await;
    let key = bkey("bridge-SLOW-COMPLETION-CANCEL-FAIL");
    backend.ensure_session(&key).await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let observer = Arc::new(BlockOnRecord {
        count: AtomicU64::new(0),
        block_at: 8,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let mut stream = backend
        .prompt_with_observers(&key, vec![], BackendObservers::diagnostic_only(observer))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("prompt must remove routing before slow completion observation");

    let entry = backend.session_entry(&key).await.unwrap();
    let agent_id = entry.agent_id.get().cloned().unwrap();
    assert!(
        backend
            .updates()
            .unwrap()
            .lock()
            .unwrap()
            .get(&agent_id)
            .is_none(),
        "the SDK-terminal route must already be removed"
    );
    assert!(
        AcpBackend::turn_prompt_accepted(&entry),
        "operation acceptance must outlive routing through completion observation"
    );

    backend.fail_cancel_send.store(true, Ordering::SeqCst);
    let cancel_observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let error = backend
        .cancel_observed(&key, cancel_observer)
        .await
        .expect_err("injected cancel delivery failure must be structured");
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Teardown,
        DiagnosticFailureClass::Transport,
        true,
    );
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(backend.unavailable.load(Ordering::SeqCst));

    release.notify_one();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("completion observer release must finish the stream"),
        Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn"
    ));
    tokio::task::yield_now().await;
    assert!(
        AcpBackend::turn_prompt_accepted_handle(&entry).is_none(),
        "turn owner must clear operation acceptance after completion"
    );
}

#[tokio::test]
async fn cancel_route_snapshot_cannot_escalate_after_turn_becomes_terminal() {
    let rec = Recorder::new("agent-sess-CANCEL-ROUTE-RACE");
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: Duration::from_millis(50),
            ..test_config()
        },
    )
    .await;
    let key = bkey("bridge-CANCEL-ROUTE-RACE");
    backend.ensure_session(&key).await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let observer = Arc::new(BlockOnRecord {
        count: AtomicU64::new(0),
        block_at: 8,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let mut stream = backend
        .prompt_with_observers(&key, vec![], BackendObservers::diagnostic_only(observer))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt route must be active before cancellation");

    // Cancel snapshots the live route and arms its grace watcher. The agent
    // then completes before grace, the driver marks the route terminal, and
    // only completion persistence remains blocked under the turn lock.
    backend.cancel(&key).await.unwrap();
    rec.prompt_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("terminal driver must reach slow completion persistence");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !backend.unavailable.load(Ordering::SeqCst),
        "a cancel watcher that saw the old route must lose to terminal ownership"
    );

    release.notify_one();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("completion persistence release must finish the stream"),
        Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn"
    ));
}

#[tokio::test]
async fn terminal_fence_closing_during_prompt_start_persistence_prevents_dispatch() {
    let rec = Recorder::new("agent-sess-FINAL-DISPATCH-FENCE");
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-FINAL-DISPATCH-FENCE");
    backend.ensure_session(&key).await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let observer = Arc::new(BlockOnRecord {
        count: AtomicU64::new(0),
        // Four cached-session transitions precede PromptStart Started.
        block_at: 5,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let backend_for_prompt = Arc::clone(&backend);
    let key_for_prompt = key.clone();
    let prompt = tokio::spawn(async move {
        backend_for_prompt
            .prompt_with_observers(
                &key_for_prompt,
                vec![],
                BackendObservers::diagnostic_only(observer),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("prompt must pass its early checks and pause before dispatch");

    let container = backend.container_reap.clone();
    AcpBackend::escalate_terminate(
        &backend.supervised,
        &container,
        &backend.reaped,
        &backend.dispatch_gate,
        &backend.unavailable,
    )
    .await;
    release.notify_one();
    let error = match tokio::time::timeout(Duration::from_secs(2), prompt)
        .await
        .expect("fenced prompt must settle")
        .unwrap()
    {
        Err(error) => error,
        Ok(_) => {
            panic!("a prompt paused before the final gate must not dispatch after fencing")
        }
    };
    assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
    assert!(
        rec.prompt_log.lock().await.is_empty(),
        "the accepted-work barrier must remain uncrossed"
    );
}

#[tokio::test]
async fn observer_failure_after_prompt_install_is_terminal_before_done() {
    let rec = Recorder::new("agent-sess-PROMPT-STORE-FAIL");
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.hang_after_cancel.store(true, Ordering::SeqCst);
    let backend = Arc::new(
        connect_recording_with(
            rec.clone(),
            AcpConfig {
                cancel_grace: Duration::from_millis(200),
                ..test_config()
            },
        )
        .await,
    );
    let key = bkey("bridge-PROMPT-STORE-FAIL");
    backend.ensure_session(&key).await.unwrap();

    // Cached-session observation writes four transitions, then prompt_start
    // Started is fifth. Reject the sixth write: PromptStart Completed, after
    // the accepted-work barrier and SDK future installation.
    let observer = Arc::new(RejectOnRecord {
        count: AtomicU64::new(0),
        reject_at: 6,
    });
    let mut stream = backend
        .prompt_with_observers(&key, vec![], BackendObservers::diagnostic_only(observer))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("observer failure must send cancellation before escalation");

    // Queue the second caller BEFORE escalation. Its initial fence check is
    // still false, and its four cached-session transitions prove it reached
    // the turn lock. The post-lock fence must stop dispatch after the first
    // driver escalates and releases that lock.
    let second_observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let backend_for_second = Arc::clone(&backend);
    let key_for_second = key.clone();
    let observer_for_second: Arc<dyn DiagnosticObserver> = second_observer.clone();
    let second = tokio::spawn(async move {
        backend_for_second
            .prompt_with_observers(
                &key_for_second,
                vec![],
                BackendObservers::diagnostic_only(observer_for_second),
            )
            .await
    });
    tokio::time::timeout(Duration::from_millis(100), async {
        while second_observer.snapshot().await.len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second prompt must queue behind the accepted turn before escalation");

    match stream.next().await {
        Some(Err(BridgeError::StoreFailure)) => {}
        other => panic!("observer failure must replace terminal success, got {other:?}"),
    }
    assert!(stream.next().await.is_none());

    assert!(
        backend.unavailable.load(Ordering::SeqCst),
        "an ignored cancel after observer failure must fence the shared connection"
    );
    let error = match tokio::time::timeout(Duration::from_secs(2), second)
        .await
        .expect("queued second prompt must settle after the first releases its lock")
        .unwrap()
    {
        Err(error) => error,
        Ok(_) => panic!("a queued caller must recheck the connection fence after the lock"),
    };
    assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
    assert_eq!(
        rec.prompt_log.lock().await.as_slice(),
        &["start"],
        "the rejected second prompt must never enter the agent"
    );
}

#[tokio::test]
async fn configure_turn_stash_is_taken_into_route() {
    let rec = Recorder::new("agent-sess-META");
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-META");
    let meta = turn_meta("ctx-meta", 7, "op-meta");

    be.configure_turn(&key, meta.clone()).await;
    let mut stream = be.prompt(&key, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt should start and keep route registered");

    {
        let updates = be.updates().expect("backend has update registry");
        let map = updates.lock().expect("update registry lock");
        let route = map
            .get(&AgentSessionId::new("agent-sess-META"))
            .expect("live prompt route registered");
        let routed = route
            .turn_meta
            .as_ref()
            .expect("turn meta moved into route");
        assert_eq!(routed.context_id.as_str(), "ctx-meta");
        assert_eq!(routed.generation, 7);
        assert_eq!(routed.op.as_str(), "op-meta");
    }

    rec.prompt_gate.notify_one();
    assert!(
        matches!(stream.next().await, Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn")
    );
}

#[tokio::test]
async fn configure_turn_take_at_entry_clears_on_missing_session() {
    let rec = Recorder::new("agent-sess-TAKE");
    let be = connect_recording(rec).await;
    let key = bkey("bridge-TAKE");
    let meta = turn_meta("ctx-take", 11, "op-take");

    be.configure_turn(&key, meta.clone()).await;
    {
        let stashed = be
            .pending_turn_meta
            .lock()
            .expect("pending_turn_meta lock")
            .get(&key)
            .cloned()
            .expect("configure_turn stashes meta");
        assert_eq!(stashed.context_id.as_str(), "ctx-take");
        assert_eq!(stashed.generation, 11);
        assert_eq!(stashed.op.as_str(), "op-take");
    }

    let taken = be
        .take_pending_turn_meta(&key)
        .expect("take at prompt entry returns stashed meta");
    assert_eq!(taken.context_id.as_str(), "ctx-take");
    assert_eq!(taken.generation, 11);
    assert_eq!(taken.op.as_str(), "op-take");
    assert!(
        be.take_pending_turn_meta(&key).is_none(),
        "take-at-entry clears stale meta even if the prompt later fails"
    );
}

fn select_current(opts: &[SessionConfigOption], id: &str) -> Option<String> {
    opts.iter().find_map(|opt| {
        if &*opt.id.0 != id {
            return None;
        }
        match &opt.kind {
            SessionConfigKind::Select(select) => Some(select.current_value.0.to_string()),
            _ => None,
        }
    })
}

#[tokio::test]
async fn recorder_advertises_and_refreshes_config_options() {
    let rec = Recorder::new("agent-sess-CONFIGOPTS");
    let be = connect_recording(rec).await;
    let cx = be.cx().expect("connection handle").clone();

    let new_resp: NewSessionResponse = cx
        .send_request(AcpBackend::new_session_request("/tmp", &[]))
        .block_task()
        .await
        .expect("session/new succeeds");
    let initial_options = new_resp
        .config_options
        .expect("recorder advertises config options");
    assert_eq!(
        select_current(&initial_options, "model").as_deref(),
        Some("default")
    );
    assert_eq!(
        select_current(&initial_options, "effort").as_deref(),
        Some("medium")
    );

    let set_resp: SetSessionConfigOptionResponse = cx
        .send_request(SetSessionConfigOptionRequest::new(
            new_resp.session_id,
            SessionConfigId::new("effort"),
            SessionConfigValueId::new("high"),
        ))
        .block_task()
        .await
        .expect("set_config_option succeeds");
    assert_eq!(
        select_current(&set_resp.config_options, "effort").as_deref(),
        Some("high"),
        "set_config_option returns refreshed config_options"
    );
}

#[tokio::test]
async fn session_new_minted_lazily_and_mapped() {
    // First `ensure_session(S)` triggers ONE session/new; the agent id is
    // stored and REUSED by subsequent calls (no second session/new).
    let rec = Recorder::new("agent-sess-1");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-A");

    let id1 = be.ensure_session(&key).await.unwrap();
    assert_eq!(id1.0.as_ref(), "agent-sess-1", "agent-minted id is mapped");
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "first ensure_session mints exactly one agent session"
    );

    // Reuse: a second ensure_session returns the SAME id, no new mint.
    let id2 = be.ensure_session(&key).await.unwrap();
    assert_eq!(id2.0.as_ref(), "agent-sess-1");
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "subsequent ensure_session reuses the stored id (no second session/new)"
    );
}

#[tokio::test]
async fn concurrent_first_prompts_mint_one_session() {
    // Two concurrent first `ensure_session(S)` calls must mint the agent
    // session EXACTLY ONCE. Gate session/new so both callers are in flight
    // simultaneously before either reply lands.
    let rec = Recorder::new("agent-sess-X");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let be = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-CONC");

    let b1 = Arc::clone(&be);
    let b2 = Arc::clone(&be);
    let k1 = key.clone();
    let k2 = key.clone();
    let h1 = tokio::spawn(async move { b1.ensure_session(&k1).await });
    let h2 = tokio::spawn(async move { b2.ensure_session(&k2).await });

    // Deterministically wait for the (single) session/new init to be in flight
    // — its handler signals on entry — before unblocking, instead of sleeping.
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("a session/new must reach the agent");
    // Release the held session/new reply (only one is ever in flight).
    rec.new_session_gate.notify_waiters();

    let r1 = h1.await.unwrap().unwrap();
    let r2 = h2.await.unwrap().unwrap();
    assert_eq!(r1.0.as_ref(), "agent-sess-X");
    assert_eq!(
        r2.0.as_ref(),
        "agent-sess-X",
        "both share the one minted id"
    );
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "concurrent first-prompts mint session/new EXACTLY ONCE"
    );
}

#[tokio::test]
async fn cancel_racing_session_creation_is_latched() {
    // A cancel issued BEFORE session/new completes must NOT be dropped: once
    // the agent id is minted, the latch fires a session/cancel for it.
    let rec = Recorder::new("agent-sess-LATCH");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let be = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-RACE");

    // Start the mint; it parks on the gate (session/new not yet answered).
    let b1 = Arc::clone(&be);
    let k1 = key.clone();
    let mint = tokio::spawn(async move { b1.ensure_session(&k1).await });
    // Wait deterministically until session/new is in flight (handler entered,
    // parked on the gate) before racing the cancel — no load-sensitive sleep.
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be in flight before the racing cancel");

    // Cancel RACES ahead of creation: only the latch should be set (the id
    // does not exist yet), so no cancel is sent on the wire YET.
    be.request_cancel(&key).await.unwrap();
    assert!(
        rec.cancels.lock().await.is_empty(),
        "cancel before session/new must not be sent against a non-existent id"
    );

    // Now let session/new finish; the minting task must flush the latch.
    rec.new_session_gate.notify_waiters();
    let minted = mint.await.unwrap().unwrap();
    assert_eq!(minted.0.as_ref(), "agent-sess-LATCH");

    // Await the recorded session/cancel deterministically.
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("latched cancel must reach the agent after session/new");
    let cancels = rec.cancels.lock().await;
    assert_eq!(
        cancels.as_slice(),
        &["agent-sess-LATCH"],
        "latched cancel fires exactly once for the freshly-minted id"
    );
}

#[tokio::test]
async fn deferred_cancel_delivery_failure_is_structured_fatal_pre_dispatch() {
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let lifecycle = AcpLifecycle::new(observer.clone(), DiagnosticRedactor::default(), None);
    let error =
        AcpBackend::deferred_cancel_delivery_failure(&lifecycle, "connection closed".to_owned())
            .await;
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.prompt_start.deferred_cancel_failed"
    );
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(!error.is_transient());
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn initializer_call_site_maps_deferred_cancel_send_failure() {
    let rec = Recorder::new("agent-sess-DEFERRED-CANCEL-CALLSITE");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    backend
        .fail_deferred_cancel_send
        .store(true, Ordering::SeqCst);
    let session = bkey("bridge-DEFERRED-CANCEL-CALLSITE");
    let observer = Arc::new(InMemoryDiagnosticObserver::new(32).unwrap());
    let backend_for_prompt = Arc::clone(&backend);
    let session_for_prompt = session.clone();
    let observer_for_prompt = observer.clone();
    let prompt = tokio::spawn(async move {
        backend_for_prompt
            .prompt_with_observers(
                &session_for_prompt,
                vec![],
                BackendObservers::diagnostic_only(observer_for_prompt),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be in flight before cancellation");
    backend.cancel(&session).await.unwrap();
    rec.new_session_gate.notify_waiters();

    let error = match prompt.await.unwrap() {
        Err(error) => error,
        Ok(_) => {
            panic!("injected deferred cancel send failure must abort before prompt dispatch")
        }
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.prompt_start.deferred_cancel_failed"
    );
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(!error.is_transient());
    let prompt_events: Vec<_> = observer
        .snapshot()
        .await
        .into_iter()
        .filter(|event| event.transition().phase() == DiagnosticPhase::PromptStart)
        .collect();
    assert_eq!(prompt_events.len(), 2);
    assert_eq!(prompt_events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(prompt_events[1].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn observed_cancel_during_mint_is_reported_as_latched() {
    let rec = Recorder::new("agent-sess-OBSERVED-CANCEL-LATCH");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let session = bkey("bridge-OBSERVED-CANCEL-LATCH");
    let backend_for_mint = Arc::clone(&backend);
    let session_for_mint = session.clone();
    let mint =
        tokio::spawn(async move { backend_for_mint.ensure_session(&session_for_mint).await });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be in flight before observed cancellation");
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    backend
        .cancel_observed(&session, observer.clone())
        .await
        .unwrap();
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].transition().code().map(|code| code.as_str()),
        Some("acp.teardown.cancel_latched")
    );
    rec.new_session_gate.notify_waiters();
    mint.await.unwrap().unwrap();
}

#[tokio::test]
async fn observed_cancel_send_failure_after_acceptance_closes_fence_and_reports_true() {
    let rec = Recorder::new("agent-sess-CANCEL-SEND-FAIL");
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let session = bkey("bridge-CANCEL-SEND-FAIL");
    let mut stream = backend.prompt(&session, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt must cross the accepted-work barrier");
    backend.fail_cancel_send.store(true, Ordering::SeqCst);
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let error = backend
        .cancel_observed(&session, observer)
        .await
        .expect_err("injected cancel delivery failure must be structured");
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::Teardown,
        DiagnosticFailureClass::Transport,
        true,
    );
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert!(backend.unavailable.load(Ordering::SeqCst));

    rec.prompt_gate.notify_waiters();
    while stream.next().await.is_some() {}
    let later = match backend.prompt(&session, vec![]).await {
        Err(error) => error,
        Ok(_) => panic!("cancel-send failure must fence later prompt dispatch"),
    };
    assert_agent_failure(
        &later,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
}

#[tokio::test]
async fn cancel_latched_during_mint_fires_exactly_once_no_double_send() {
    // B2 regression: a cancel issued WHILE session/new is in flight must be
    // delivered EXACTLY ONCE once the id is minted — never lost (the bug:
    // in-closure drain ran before OnceCell published the id, so a concurrent
    // request_cancel saw get()==None, didn't send, and the latch was cleared
    // → lost), and never double-sent (drain + request_cancel both fire).
    let rec = Recorder::new("agent-sess-B2");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let be = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-B2");

    // Mint parks on the gate (session/new entered but not yet answered).
    let b1 = Arc::clone(&be);
    let k1 = key.clone();
    let mint = tokio::spawn(async move { b1.ensure_session(&k1).await });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be in flight before the racing cancel");

    // Cancel races ahead of the id becoming observable: it stores the latch
    // and (since the id does not exist yet) sends nothing on the wire.
    be.request_cancel(&key).await.unwrap();
    assert!(
        rec.cancels.lock().await.is_empty(),
        "cancel before the id is observable must not be sent yet"
    );

    // Release session/new; the shielded init task publishes the id and flushes the
    // latched cancel against the freshly-published id.
    rec.new_session_gate.notify_waiters();
    let minted = mint.await.unwrap().unwrap();
    assert_eq!(minted.0.as_ref(), "agent-sess-B2");

    // Exactly one session/cancel must land — proving not-lost.
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("latched cancel must reach the agent after the id is minted");

    // A SECOND cancel on the now-active (reused) session goes straight out via
    // request_cancel (id observable), so we expect exactly two total — proving
    // the first was neither lost nor double-sent (a double would make this 3).
    be.request_cancel(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("post-mint cancel reaches the agent");

    let cancels = rec.cancels.lock().await;
    assert_eq!(
        cancels.as_slice(),
        &["agent-sess-B2", "agent-sess-B2"],
        "latched cancel fires exactly once (not lost, not doubled); the later \
             cancel fires once via the observable-id path"
    );
}

#[tokio::test]
async fn second_prompt_on_active_session_serializes() {
    // [Cx-M2] Two turns for the same bridge session must run SEQUENTIALLY.
    // The recording agent holds each prompt open on `prompt_gate`; if the
    // turn lock failed, both turns would "start" before either "end" and the
    // ordering log would interleave (start,start,...). With the lock, the
    // log MUST be start,end,start,end. The streaming `prompt` holds the turn
    // lock in its driver task for the whole turn, so the SECOND `prompt`
    // call blocks acquiring the lock until the first turn completes.
    let rec = Recorder::new("agent-sess-SEQ");
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let be = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-SEQ");

    // Pre-mint so neither turn pays the session/new cost inside the lock.
    be.ensure_session(&key).await.unwrap();

    // Turn 1: kick off the prompt and a task that drains its stream to Done.
    let mut s1 = be.prompt(&key, vec![]).await.unwrap();
    let d1 = tokio::spawn(async move { while s1.next().await.is_some() {} });

    // Wait for turn 1 to actually START (its driver holds the lock).
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("turn 1 starts");

    // Subscribe to turn 2's potential start BEFORE spawning it, so a
    // (broken-lock) start can never slip past us between spawn and wait. The
    // `Notified` future is registered as a waiter the moment it's polled.
    let turn2_start = rec.prompt_started.notified();
    tokio::pin!(turn2_start);
    // Poll once to register as a waiter without blocking (Pending expected:
    // turn 2 hasn't started, nor has it even been spawned yet).
    let _ = futures::poll!(turn2_start.as_mut());

    // Turn 2: this `prompt` call blocks acquiring the turn lock (held by
    // turn 1's driver). Drive it from a task so we can observe it WAITING.
    let be2 = Arc::clone(&be);
    let key2 = key.clone();
    let h2 = tokio::spawn(async move {
        let mut s2 = be2.prompt(&key2, vec![]).await.unwrap();
        while s2.next().await.is_some() {}
    });

    // Turn 2 MUST stay blocked on the lock while turn 1 holds it. Deterministic
    // gate (no timing proxy): a BROKEN lock lets turn 2 start, which fires
    // `prompt_started` — so we wait on the pre-registered `turn2_start` notify
    // and REQUIRE it to TIME OUT (turn 2 stayed blocked). With a working lock
    // the wait always elapses; with a broken lock turn 2's start resolves the
    // notify before the bound and the test fails reliably (not a sleep proxy).
    assert!(
        tokio::time::timeout(Duration::from_millis(200), turn2_start.as_mut())
            .await
            .is_err(),
        "second turn must stay blocked on the lock while turn 1 holds it \
             (a broken lock would fire prompt_started before the bound)"
    );
    // And the agent's own log confirms exactly one start outstanding.
    assert_eq!(
        rec.prompt_log.lock().await.as_slice(),
        &["start"],
        "second turn must WAIT for the first (no interleave)"
    );

    // Release turn 1; it ends (driver drops the lock), then turn 2 starts.
    // Reuse the SAME pre-registered `turn2_start` waiter to observe turn 2's
    // actual start (avoids a second registered waiter racing the notify).
    rec.prompt_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), turn2_start.as_mut())
        .await
        .expect("turn 2 starts after turn 1 released");
    rec.prompt_gate.notify_one(); // unblock turn 2

    d1.await.unwrap();
    h2.await.unwrap();

    assert_eq!(
        rec.prompt_log.lock().await.as_slice(),
        &["start", "end", "start", "end"],
        "turns run strictly sequentially, never interleaved"
    );
}

// ── Task 3: streaming session/prompt + agent_message_chunk fan-in ──────────

#[tokio::test]
async fn prompt_streams_text_then_done() {
    // The agent emits two `agent_message_chunk`s then returns end_turn; the
    // stream must yield Update::Text×2 in order, then Update::Done{end_turn}.
    let rec = Recorder::new("agent-sess-STREAM");
    rec.set_updates(vec![
        ScriptedUpdate::Text("hello "),
        ScriptedUpdate::Text("world"),
    ])
    .await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-STREAM");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "hello "));
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "world"));
    assert!(
        matches!(s.next().await, Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn")
    );
    assert!(s.next().await.is_none(), "stream terminates after Done");
}

#[tokio::test]
async fn prompt_observed_routes_rich_to_sink() {
    let rec = Recorder::new("agent-sess-RICH");
    rec.set_updates(vec![
        ScriptedUpdate::ToolCall,
        ScriptedUpdate::Text("visible"),
    ])
    .await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RICH");
    let sink = Arc::new(CountingSink::default());
    let dyn_sink: Arc<dyn RichEventSink> = sink.clone();

    let mut stream = be.prompt_observed(&key, vec![], dyn_sink).await.unwrap();
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item);
    }

    assert_eq!(sink.records(), 1, "tool call routed to rich sink");
    assert_eq!(items.len(), 2, "stream yields only text + terminal done");
    assert!(matches!(&items[0], Ok(Update::Text(t)) if t == "visible"));
    assert!(matches!(&items[1], Ok(Update::Done { stop_reason, .. }) if stop_reason == "end_turn"));
    assert!(
        items
            .iter()
            .all(|item| !matches!(item, Ok(Update::Permission(_)))),
        "rich events must not surface as permission/update stream items"
    );
}

#[tokio::test]
async fn usage_update_reaches_prompt_stream() {
    let rec = Recorder::new("agent-sess-USAGE");
    rec.set_updates(vec![
        ScriptedUpdate::Usage(100, 1000),
        ScriptedUpdate::Text("hi"),
    ])
    .await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-USAGE");

    let mut stream = be.prompt(&key, vec![]).await.unwrap();
    let mut items = Vec::new();
    while let Some(it) = stream.next().await {
        items.push(it);
    }

    let usage_pos = items
        .iter()
        .position(|it| matches!(it, Ok(Update::Usage(s)) if s.used == Some(100)));
    let done_pos = items
        .iter()
        .position(|it| matches!(it, Ok(Update::Done { .. })));
    assert!(
        matches!(usage_pos.zip(done_pos), Some((u, d)) if u < d),
        "usage must traverse TurnEvent -> unfold -> BackendStream before Done"
    );
}

#[tokio::test]
async fn prompt_response_usage_reaches_prompt_stream_before_done() {
    let rec = Recorder::new("agent-sess-END-USAGE");
    rec.set_terminal_usage(321, 300, 21).await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-END-USAGE");

    let mut stream = be.prompt(&key, vec![]).await.unwrap();
    let mut items = Vec::new();
    while let Some(it) = stream.next().await {
        items.push(it);
    }

    let usage_pos = items.iter().position(|it| {
        matches!(
            it,
            Ok(Update::Usage(s))
                if s.used.is_none()
                    && s.size.is_none()
                    && s.cost.is_none()
                    && s.terminal.as_ref().is_some_and(|usage|
                        usage.total_tokens == 321
                            && usage.input_tokens == Some(300)
                            && usage.output_tokens == Some(21)
                    )
        )
    });
    let done_pos = items
        .iter()
        .position(|it| matches!(it, Ok(Update::Done { .. })));
    assert!(
        matches!(usage_pos.zip(done_pos), Some((u, d)) if u < d),
        "PromptResponse.usage must surface as Update::Usage before Done"
    );
}

#[tokio::test]
async fn prompt_ignores_unmodeled_updates() {
    // Between the two text chunks the agent emits an agent_thought_chunk and
    // a plan (both unmodeled). The tolerant reader drops them: the stream
    // still yields exactly the two texts + Done.
    let rec = Recorder::new("agent-sess-IGN");
    rec.set_updates(vec![
        ScriptedUpdate::Thought("(thinking)"),
        ScriptedUpdate::Text("A"),
        ScriptedUpdate::Plan,
        ScriptedUpdate::Text("B"),
        ScriptedUpdate::Thought("(more thinking)"),
    ])
    .await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-IGN");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "A"));
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "B"));
    assert!(
        matches!(s.next().await, Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn")
    );
    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn prompt_maps_stop_reasons() {
    // A non-end_turn StopReason must map correctly onto Update::Done. Check
    // two: max_tokens and cancelled.
    // NOTE: the Cancelled entry uses STOP_REASON_CANCELLED (the shared const)
    // to pin the const's VALUE to the ACP wire spelling. Any change to the
    // const string is caught here; both producer and consumer reference the
    // same const, so drift between them is impossible.
    for (sr, expected) in [
        (StopReason::MaxTokens, "max_tokens"),
        (StopReason::Cancelled, STOP_REASON_CANCELLED),
    ] {
        let rec = Recorder::new("agent-sess-SR");
        rec.set_stop_reason(sr).await;
        let be = connect_recording(rec.clone()).await;
        let key = bkey("bridge-SR");

        let mut s = be.prompt(&key, vec![]).await.unwrap();
        let last = loop {
            match s.next().await {
                Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
                Some(_) => continue,
                None => panic!("stream ended without a Done"),
            }
        };
        assert_eq!(last, expected, "StopReason {sr:?} maps to {expected}");
    }
}

#[tokio::test]
async fn prompt_turn_error_surfaces_as_stream_err() {
    // A transport/agent error mid-turn (here: the agent FAILS `session/prompt`
    // with a JSON-RPC error, deterministically gated by `fail_prompt`) must
    // surface as a terminal `Err` on the BackendStream — NOT a silent
    // `Ok(Update::Done{"unknown"})`. The Err is what downstream re-yields so
    // the inbound A2A caller is reported `Failed`, not a clean `Completed`.
    let rec = Recorder::new("agent-sess-FAIL");
    // Stream a chunk first, THEN fail: proves chunks already delivered still
    // flow and the failure is the terminal item (not a swallowed Done).
    rec.set_updates(vec![ScriptedUpdate::Text("partial")]).await;
    rec.fail_prompt.store(true, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-FAIL");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    // The streamed chunk arrives first (ordering preserved).
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "partial"));
    // The turn's terminal item is an Err — NOT a Done.
    match s.next().await {
        Some(Err(error)) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::PromptStream,
                DiagnosticFailureClass::Unknown,
                true,
            );
            assert_eq!(diagnostic.code().as_str(), "upstream.unknown");
            assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
        }
        other => {
            panic!("prompt-turn error must surface as terminal Err(AgentCrashed), got {other:?}")
        }
    }
    // Stream ends after the terminal Err (no trailing Done).
    assert!(
        s.next().await.is_none(),
        "stream terminates after the error item"
    );

    // The agent recorded the turn-start then a fail (not an end) — confirming
    // the prompt reached the agent and the failure path was the one taken.
    assert_eq!(
        rec.prompt_log.lock().await.as_slice(),
        &["start", "fail"],
        "agent saw the prompt start then failed the turn"
    );
}

#[tokio::test]
async fn cancel_sends_session_cancel_for_active_session() {
    // Minimal SDK-fake-agent cancel test (Task 4 owns completion semantics):
    // a cancel on an active session sends `session/cancel` for its agent id.
    let rec = Recorder::new("agent-sess-CAN");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-CAN");

    // Make the session active (minted) so cancel goes straight out.
    be.ensure_session(&key).await.unwrap();
    be.cancel(&key).await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("cancel must reach the agent");
    assert_eq!(rec.cancels.lock().await.as_slice(), &["agent-sess-CAN"]);
}

// ── Task 4: cancel completion = the prompt RESULT ──────────────────────────

#[tokio::test]
async fn cancel_completion_is_the_prompt_result() {
    // Spec §5.3: cancellation COMPLETION is the prompt RESULT (StopReason::
    // Cancelled → Update::Done{"cancelled"}), NOT the act of sending
    // `session/cancel`. The fake agent emits one chunk, then WAITS for
    // `session/cancel` before returning `StopReason::Cancelled`. We read the
    // first Text, issue `cancel(S)`, and assert: (a) the agent recorded the
    // `session/cancel`, and (b) the stream completes with Done{"cancelled"} —
    // which can only arrive AFTER the cancelled RESULT, since the agent blocks
    // until it sees the cancel. Deterministic gates, no sleeps.
    let rec = Recorder::new("agent-sess-CCR");
    rec.set_updates(vec![ScriptedUpdate::Text("chunk-1")]).await;
    rec.set_stop_reason(StopReason::Cancelled).await;
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-CCR");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    // First the streamed chunk arrives (the turn is in flight, NOT yet done).
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "chunk-1"));

    // Now cancel. The agent is blocked waiting for exactly this notification.
    be.cancel(&key).await.unwrap();

    // The agent must record the session/cancel for the in-flight turn's id.
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("cancel must reach the agent");
    assert_eq!(rec.cancels.lock().await.as_slice(), &["agent-sess-CCR"]);

    // The stream completes via the agent's Cancelled RESULT → Done{"cancelled"}.
    // (It could NOT have completed before the cancel: the agent blocked on it.)
    match tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("stream must complete after the cancelled result")
    {
        Some(Ok(Update::Done { stop_reason, .. })) => {
            assert_eq!(
                stop_reason, "cancelled",
                "completion is the Cancelled RESULT"
            );
        }
        other => panic!("expected Done{{\"cancelled\"}}, got {other:?}"),
    }
    assert!(s.next().await.is_none(), "stream terminates after Done");
}

#[tokio::test]
async fn cancel_racing_creation_still_cancels() {
    // A cancel issued BEFORE `session/new` completes must not be dropped: after
    // the id is minted, EXACTLY ONE `session/cancel` reaches the agent, and the
    // subsequent turn completes CANCELLED (completion = the Cancelled result).
    let rec = Recorder::new("agent-sess-RC");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    // The turn, once it runs, blocks for the cancel then returns Cancelled —
    // so the latched cancel both lands AND drives the turn to completion.
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.set_stop_reason(StopReason::Cancelled).await;
    let be = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-RC");

    // Start the prompt; its `ensure_session` parks on the gated `session/new`.
    let b1 = Arc::clone(&be);
    let k1 = key.clone();
    let prompt = tokio::spawn(async move {
        let mut s = b1.prompt(&k1, vec![]).await.unwrap();
        let mut last = None;
        while let Some(item) = s.next().await {
            last = Some(item);
        }
        last
    });
    // Wait until `session/new` is in flight (handler entered, parked on gate).
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be in flight before the racing cancel");

    // Cancel RACES ahead of creation: only the latch is set (id not yet minted),
    // so nothing is on the wire yet.
    be.cancel(&key).await.unwrap();
    assert!(
        rec.cancels.lock().await.is_empty(),
        "cancel before session/new must not be sent against a non-existent id"
    );

    // Release session/new; the minting task flushes the latched cancel, which
    // also unblocks the (cancel-waiting) turn → it returns Cancelled.
    rec.new_session_gate.notify_waiters();

    // Exactly one session/cancel reaches the agent for the freshly-minted id.
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("latched cancel must reach the agent after session/new");
    assert_eq!(rec.cancels.lock().await.as_slice(), &["agent-sess-RC"]);

    // And the turn completes CANCELLED (the result), not via the notification.
    let last = tokio::time::timeout(Duration::from_secs(2), prompt)
        .await
        .expect("the racing-cancel turn must complete, not hang")
        .unwrap();
    match last {
        Some(Ok(Update::Done { stop_reason, .. })) => {
            assert_eq!(
                stop_reason, "cancelled",
                "racing cancel completes the turn cancelled"
            );
        }
        other => panic!("expected terminal Done{{\"cancelled\"}}, got {other:?}"),
    }
}

#[tokio::test]
async fn cancelling_initializer_waiter_does_not_orphan_or_remint_session() {
    let rec = Recorder::new("agent-sess-INIT-SHIELDED");
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let key = bkey("bridge-INIT-SHIELDED");
    let observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
    let observer_dyn: Arc<dyn DiagnosticObserver> = observer.clone();
    let observer_weak = Arc::downgrade(&observer_dyn);

    let backend_for_first = Arc::clone(&backend);
    let key_for_first = key.clone();
    let observer_for_first = observer_dyn;
    let first = tokio::spawn(async move {
        backend_for_first
            .prompt_with_observers(
                &key_for_first,
                vec![],
                BackendObservers::diagnostic_only(observer_for_first),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), rec.new_session_started.notified())
        .await
        .expect("session/new must be dispatched before caller cancellation");

    // Dropping the original waiter used to cancel OnceCell's initializer,
    // leaving SessionCreate Started open and causing the next caller to mint
    // a second agent session.
    first.abort();
    let _ = first.await;
    rec.new_session_gate.notify_waiters();

    let entry = backend.session_entry(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while entry.agent_id.get().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shielded initializer must publish the minted session");

    let events = observer.snapshot().await;
    for phase in [DiagnosticPhase::SessionCreate, DiagnosticPhase::ConfigApply] {
        let terminal = events
            .iter()
            .rfind(|event| event.transition().phase() == phase)
            .expect("started initialization phase must have a terminal event");
        assert_ne!(terminal.transition().status(), PhaseStatus::Started);
    }
    drop(observer);
    tokio::task::yield_now().await;
    assert!(
        observer_weak.upgrade().is_none(),
        "completed shielded initialization must release its operation observer"
    );

    let second_observer = Arc::new(InMemoryDiagnosticObserver::new(16).unwrap());
    let mut stream = backend
        .prompt_with_observers(
            &key,
            vec![],
            BackendObservers::diagnostic_only(second_observer),
        )
        .await
        .unwrap();
    while stream.next().await.is_some() {}
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "a cancelled waiter must not cause a second session/new"
    );
}

#[tokio::test]
async fn cancel_hung_agent_is_terminated_within_grace() {
    // A hung agent that receives `session/cancel` but NEVER returns must not
    // hang the caller forever. With a SHORT cancel grace, the backend escalates
    // (fires the per-turn kill switch — and would `terminate()` a real child)
    // so the turn ends with a terminal Err WITHIN the grace bound. An outer
    // `timeout` makes a regression (no escalation) fail fast instead of hanging.
    let rec = Recorder::new("agent-sess-HUNG");
    rec.set_updates(vec![ScriptedUpdate::Text("partial")]).await;
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.hang_after_cancel.store(true, Ordering::SeqCst);
    let cfg = AcpConfig {
        cancel_grace: Duration::from_millis(150),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-HUNG");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    // The streamed chunk arrives; the turn is in flight.
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "partial"));

    // Cancel; the agent records it but then hangs forever (never responds).
    be.cancel(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("cancel must reach the (hung) agent");

    // The turn MUST be terminated within the grace bound: the stream ends with
    // a terminal Err (the kill-switch escalation), not a hang. Bound it well
    // above the 150ms grace but far below a "hung" wall so a regression fails.
    match tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("hung turn must be terminated within grace, not hang")
    {
        Some(Err(error)) => {
            assert_agent_failure(
                &error,
                DiagnosticPhase::PromptStream,
                DiagnosticFailureClass::AgentProcess,
                true,
            );
        }
        other => panic!("hung-agent escalation must end the turn with Err, got {other:?}"),
    }
    assert!(
        s.next().await.is_none(),
        "stream terminates after the escalation Err"
    );

    // Escalation kills the shared process connection. The lock is released,
    // but a later prompt must be fenced rather than overlap the still-running
    // in-process fake (or target a dead real process).
    let error = match tokio::time::timeout(Duration::from_secs(2), be.prompt(&key, vec![]))
        .await
        .expect("a fenced prompt must return promptly")
    {
        Err(error) => error,
        Ok(_) => panic!("a prompt after shared-connection escalation must be rejected"),
    };
    assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
    assert_eq!(rec.prompt_log.lock().await.as_slice(), &["start"]);
}

#[tokio::test]
async fn dropping_stream_cancels_agent_turn() {
    // If the CONSUMER drops the returned BackendStream mid-turn (client
    // disconnect), the agent turn must be CANCELLED (not left running holding
    // the turn lock). The agent gates its prompt open; we drop the stream,
    // assert the agent records a `session/cancel`, then let it respond and
    // assert the turn lock RELEASED (a subsequent prompt on S proceeds).
    let rec = Recorder::new("agent-sess-DROP");
    rec.set_updates(vec![ScriptedUpdate::Text("streaming")])
        .await;
    // Hold the turn open so it is unambiguously in flight when we drop.
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-DROP");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    // The turn is in flight (chunk delivered; prompt handler parked on gate).
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "streaming"));

    // Consumer disconnects: drop the stream. The driver's `done_sender.closed()`
    // branch must fire and send `session/cancel` for this turn's agent id.
    drop(s);
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("dropping the stream must cancel the agent turn");
    assert_eq!(rec.cancels.lock().await.as_slice(), &["agent-sess-DROP"]);

    // Let the (now-cancelled) turn finish so the driver releases the lock.
    rec.prompt_gate.notify_one();
    rec.gate_prompt.store(false, Ordering::SeqCst);

    // The turn lock must have released: a subsequent prompt on S proceeds and
    // completes (it would block forever if the dropped turn still held it).
    let mut s2 = tokio::time::timeout(Duration::from_secs(2), be.prompt(&key, vec![]))
        .await
        .expect("a fresh prompt must acquire the released turn lock")
        .unwrap();
    let done = loop {
        match tokio::time::timeout(Duration::from_secs(2), s2.next())
            .await
            .expect("fresh turn must complete")
        {
            Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
            Some(_) => continue,
            None => panic!("fresh turn ended without Done"),
        }
    };
    assert_eq!(
        done, "end_turn",
        "the dropped turn released the lock → next turn runs"
    );
}

// ── Slice 7b: E9 watchdog driver terminal ────────────────────────────────

#[tokio::test]
async fn watchdog_cancels_a_hung_turn_as_timed_out() {
    let rec = Recorder::new("agent-sess-WD-HUNG");
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let cfg = AcpConfig {
        watchdog: Some(bridge_core::domain::WatchdogConfig {
            idle_timeout: Duration::from_secs(10),
            hard_wall_clock: Duration::from_millis(50),
        }),
        cancel_grace: Duration::from_millis(25),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-WD-HUNG");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt must reach the fake agent");

    match tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("watchdog must terminate the hung turn")
    {
        Some(Err(error)) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::PromptStream,
                DiagnosticFailureClass::Timeout,
                true,
            );
            assert_eq!(diagnostic.code().as_str(), "acp.prompt.watchdog_timeout");
            assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
        }
        other => panic!("watchdog terminal must be a structured timeout, got {other:?}"),
    }
    assert!(s.next().await.is_none(), "stream terminates after timeout");

    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("watchdog must first send session/cancel");
    assert_eq!(rec.cancels.lock().await.as_slice(), &["agent-sess-WD-HUNG"]);
}

#[tokio::test]
async fn watchdog_does_not_trip_active_or_unmodeled_turn() {
    for (agent_id, updates) in [
        (
            "agent-sess-WD-ACTIVE",
            vec![
                ScriptedUpdate::Text("a"),
                ScriptedUpdate::Delay(Duration::from_millis(20)),
                ScriptedUpdate::Text("b"),
                ScriptedUpdate::Delay(Duration::from_millis(20)),
                ScriptedUpdate::Text("c"),
                ScriptedUpdate::Delay(Duration::from_millis(20)),
            ],
        ),
        (
            "agent-sess-WD-UNMODELED",
            vec![
                ScriptedUpdate::Thought("a"),
                ScriptedUpdate::Delay(Duration::from_millis(20)),
                ScriptedUpdate::Thought("b"),
                ScriptedUpdate::Delay(Duration::from_millis(20)),
                ScriptedUpdate::Thought("c"),
                ScriptedUpdate::Delay(Duration::from_millis(20)),
            ],
        ),
    ] {
        let rec = Recorder::new(agent_id);
        rec.set_updates(updates).await;
        let cfg = AcpConfig {
            watchdog: Some(bridge_core::domain::WatchdogConfig {
                idle_timeout: Duration::from_millis(100),
                hard_wall_clock: Duration::from_secs(10),
            }),
            ..test_config()
        };
        let be = connect_recording_with(rec.clone(), cfg).await;
        let key = bkey("bridge-WD-ACTIVE");

        let mut s = be.prompt(&key, vec![]).await.unwrap();
        let terminal = loop {
            match tokio::time::timeout(Duration::from_secs(2), s.next())
                .await
                .expect("active turn must complete without watchdog timeout")
            {
                Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
                Some(Ok(_)) => continue,
                Some(Err(err)) => panic!("active turn must not fail: {err:?}"),
                None => panic!("stream ended without Done"),
            }
        };
        assert_eq!(terminal, "end_turn");
        assert!(
            rec.cancels.lock().await.is_empty(),
            "watchdog must not cancel an active turn"
        );
    }
}

#[tokio::test]
async fn no_watchdog_config_behaves_identically() {
    // With no `[agents.watchdog]`: no watchdog task is spawned, the driver's
    // watchdog select arm is a never-resolving `pending()`, and the handler's
    // activity bump is a no-op (`watch=None`). NB the outer select gained
    // `biased;` (a whole-branch review fix), so arm *arbitration* changed even
    // on the disabled path — but only benignly: a ready `prompt_fut` is now
    // preferred deterministically over the (here-`pending`) watchdog arm, which
    // is strictly-no-worse than the prior random choice. Behaviour is therefore
    // identical, not literally byte-identical scheduling.
    let rec = Recorder::new("agent-sess-NO-WD");
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-NO-WD");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt must reach the fake agent");

    assert!(
        tokio::time::timeout(Duration::from_millis(150), s.next())
            .await
            .is_err(),
        "with watchdog disabled, a silent in-flight turn must not time out locally"
    );
    assert!(
        rec.cancels.lock().await.is_empty(),
        "with watchdog disabled, no local watchdog cancel is sent"
    );

    rec.gate_prompt.store(false, Ordering::SeqCst);
    rec.prompt_gate.notify_one();
    match tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("released no-watchdog turn should complete")
    {
        Some(Ok(Update::Done { stop_reason, .. })) => assert_eq!(stop_reason, "end_turn"),
        other => panic!("expected natural Done after releasing the fake agent, got {other:?}"),
    }
    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn watchdog_timeout_overrides_an_honored_cancel_within_grace() {
    // PFIX-F sharp edge: when the watchdog fires, it sends `session/cancel`,
    // then awaits the prompt within `cancel_grace`. If the agent HONORS that
    // cancel and returns a clean `StopReason::Cancelled` result WITHIN grace,
    // the driver must STILL surface `AgentTimedOut` — the watchdog arm DISCARDS
    // the inner prompt outcome (`timed_out_local` already set). A regression
    // that forwarded the agent's `Done{cancelled}` would mis-report the turn as
    // a clean user cancel rather than a forced timeout. Grace is generous (2s)
    // so the agent's response arrives well inside the inner select → the
    // `&mut prompt_fut` arm wins (not the grace-sleep escalation), exercising
    // exactly the honored-within-grace path.
    let rec = Recorder::new("agent-sess-WD-HONOR");
    // Agent waits for the cancel, then responds with a real Cancelled result.
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.set_stop_reason(StopReason::Cancelled).await;
    let cfg = AcpConfig {
        watchdog: Some(bridge_core::domain::WatchdogConfig {
            idle_timeout: Duration::from_secs(10),
            hard_wall_clock: Duration::from_millis(50),
        }),
        cancel_grace: Duration::from_secs(2),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-WD-HONOR");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("prompt must reach the fake agent");

    // The watchdog fires (wall-clock 50ms), sends session/cancel; the agent
    // honors it and returns Cancelled within grace — yet the terminal is
    // a structured timeout, NOT a Done{cancelled}.
    match tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("watchdog must terminate the turn even when the agent honors cancel")
    {
        Some(Err(error)) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::PromptStream,
                DiagnosticFailureClass::Timeout,
                true,
            );
            assert_eq!(diagnostic.code().as_str(), "acp.prompt.watchdog_timeout");
        }
        other => {
            panic!("an honored-within-grace cancel must STILL be a timeout, got {other:?}")
        }
    }
    assert!(s.next().await.is_none(), "stream terminates after timeout");

    // The agent did observe the watchdog's session/cancel (proves the honored
    // path, not a process kill).
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("watchdog must have sent session/cancel for the agent to honor");
    assert_eq!(
        rec.cancels.lock().await.as_slice(),
        &["agent-sess-WD-HONOR"]
    );
}

#[tokio::test]
async fn watchdog_preserves_sdk_failure_returned_during_cancel_grace() {
    let rec = Recorder::new("agent-sess-WD-CAUSE");
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.fail_prompt.store(true, Ordering::SeqCst);
    let cfg = AcpConfig {
        watchdog: Some(bridge_core::domain::WatchdogConfig {
            idle_timeout: Duration::from_secs(10),
            hard_wall_clock: Duration::from_millis(50),
        }),
        cancel_grace: Duration::from_secs(2),
        ..test_config()
    };
    let backend = connect_recording_with(rec.clone(), cfg).await;
    let mut stream = backend
        .prompt(&bkey("bridge-WD-CAUSE"), vec![])
        .await
        .unwrap();

    let error = match tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("watchdog must settle after the agent returns its SDK error")
    {
        Some(Err(error)) => error,
        other => panic!("watchdog must remain the typed terminal, got {other:?}"),
    };
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStream,
        DiagnosticFailureClass::Timeout,
        true,
    );
    assert!(
        diagnostic
            .causes()
            .iter()
            .any(|cause| cause.contains("agent failed the turn")),
        "the deeper SDK cause returned during grace must not be discarded: {:?}",
        diagnostic.causes()
    );
}

// ── Activity liveness I1: silence cutoff and turn work cutoff ────────────
//
// These run on paused tokio time: the fake agent's `Delay`s and the turn's liveness
// timer advance one virtual clock, so a half-hour silence costs nothing and the
// instant a turn ends is exact.

fn minutes(n: u64) -> Duration {
    Duration::from_secs(n * 60)
}

/// A short cancel grace, so a cutoff that lands while the fake agent is still mid-script
/// settles promptly instead of waiting out the default grace.
fn liveness_config() -> AcpConfig {
    AcpConfig {
        cancel_grace: Duration::from_millis(10),
        ..test_config()
    }
}

fn agent_liveness(
    silence_cutoff_secs: Option<u64>,
    work_cutoff_secs: Option<u64>,
) -> Option<bridge_core::domain::AgentLivenessConfig> {
    let parse = |secs: Option<u64>| {
        secs.map(|secs| bridge_core::turn_liveness::parse_liveness_secs_v1(secs).unwrap())
    };
    Some(bridge_core::domain::AgentLivenessConfig {
        silence_cutoff: parse(silence_cutoff_secs),
        work_cutoff: parse(work_cutoff_secs),
    })
}

fn liveness_meta(
    liveness: bridge_core::turn_liveness::TurnLivenessRequestV1,
) -> bridge_core::permission::TurnMeta {
    bridge_core::permission::TurnMeta {
        liveness,
        ..turn_meta("ctx-liveness", 1, "op-liveness")
    }
}

/// The agent emits `updates`, then stays silent until the bridge cancels the turn, and
/// answers that cancel with `Cancelled`.
async fn silent_after(minted_id: &'static str, updates: Vec<ScriptedUpdate>) -> Recorder {
    let rec = Recorder::new(minted_id);
    rec.set_updates(updates).await;
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.set_stop_reason(StopReason::Cancelled).await;
    rec
}

/// The agent emits `updates`, then ends the turn.
async fn ends_after(minted_id: &'static str, updates: Vec<ScriptedUpdate>) -> Recorder {
    let rec = Recorder::new(minted_id);
    rec.set_updates(updates).await;
    rec
}

/// Run one turn to its terminal: the `Done` stop reason or the failure, and the virtual
/// time the turn took. A turn no bound ends fails the test after a virtual day.
async fn liveness_turn(
    backend: &AcpBackend,
    key: &str,
    meta: Option<bridge_core::permission::TurnMeta>,
) -> (Result<String, BridgeError>, Duration) {
    liveness_turn_with(backend, key, meta, None).await
}

/// [`liveness_turn`], recording the turn's lifecycle transitions with `observer` if given.
async fn liveness_turn_with(
    backend: &AcpBackend,
    key: &str,
    meta: Option<bridge_core::permission::TurnMeta>,
    observer: Option<Arc<dyn DiagnosticObserver>>,
) -> (Result<String, BridgeError>, Duration) {
    let key = bkey(key);
    if let Some(meta) = meta {
        backend.configure_turn(&key, meta).await;
    }
    let start = tokio::time::Instant::now();
    let mut stream = match observer {
        Some(observer) => {
            backend
                .prompt_with_observers(&key, vec![], BackendObservers::diagnostic_only(observer))
                .await
        }
        None => backend.prompt(&key, vec![]).await,
    }
    .unwrap();
    let terminal = tokio::time::timeout(minutes(24 * 60), async {
        loop {
            match stream.next().await {
                Some(Ok(Update::Done { stop_reason, .. })) => break Ok(stop_reason),
                Some(Ok(_)) => {}
                Some(Err(error)) => break Err(error),
                None => panic!("liveness turn ended without a terminal"),
            }
        }
    })
    .await
    .expect("no liveness bound ended the turn within a virtual day");
    (terminal, start.elapsed())
}

fn assert_liveness_cutoff<'a>(
    terminal: &'a Result<String, BridgeError>,
    code: &str,
) -> &'a FailureDiagnostic {
    let Err(error) = terminal else {
        panic!("expected {code}, the turn ended {terminal:?}");
    };
    let diagnostic = assert_agent_failure(
        error,
        DiagnosticPhase::PromptStream,
        DiagnosticFailureClass::Timeout,
        true,
    );
    assert_eq!(diagnostic.code().as_str(), code);
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    diagnostic
}

fn assert_completed(terminal: &Result<String, BridgeError>) {
    assert!(
        matches!(terminal, Ok(stop_reason) if stop_reason == "end_turn"),
        "expected the turn to complete, it ended {terminal:?}"
    );
}

/// The turn ended at `expected` on the virtual clock, give or take the timer's
/// millisecond rounding and the short cancel grace.
fn assert_ended_at(elapsed: Duration, expected: Duration) {
    assert!(
        elapsed >= expected && elapsed < expected + Duration::from_secs(1),
        "the turn ended at {elapsed:?}, expected {expected:?}"
    );
}

fn tool_ids(prefix: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("{prefix}-{index}"))
        .collect()
}

/// I1 test 1.
#[tokio::test(start_paused = true)]
async fn default_silence_cutoff_ends_a_silent_turn_at_thirty_minutes() {
    let rec = silent_after("agent-sess-LV-SILENT", vec![]).await;
    let backend = connect_recording_with(rec.clone(), liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-SILENT", None).await;

    let diagnostic = assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert!(
        diagnostic.causes().iter().any(|cause| cause
            == "ACP prompt had no activity for 1800s with no tool call or permission open"),
        "{:?}",
        diagnostic.causes()
    );
    assert_ended_at(elapsed, minutes(30));
    assert_eq!(
        rec.cancels.lock().await.as_slice(),
        &["agent-sess-LV-SILENT"],
        "the cutoff cancels the agent's turn first"
    );
}

/// I1 test 2.
#[tokio::test(start_paused = true)]
async fn an_open_tool_call_pauses_the_silence_clock() {
    let rec = ends_after(
        "agent-sess-LV-TOOL",
        vec![
            ScriptedUpdate::OpenTool("cargo-test".into(), ToolCallStatus::InProgress),
            ScriptedUpdate::Delay(minutes(40)),
            ScriptedUpdate::ToolStatus("cargo-test".into(), ToolCallStatus::Completed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec.clone(), liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-TOOL", None).await;

    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(40));
    assert!(rec.cancels.lock().await.is_empty());
}

/// I1 test 3.
#[tokio::test(start_paused = true)]
async fn unknown_tool_ids_pause_on_progress_and_not_on_close() {
    // A close for an id never opened is activity, but it opens nothing.
    let rec = silent_after(
        "agent-sess-LV-GHOST",
        vec![
            ScriptedUpdate::Delay(minutes(5)),
            ScriptedUpdate::ToolStatus("never-opened".into(), ToolCallStatus::Completed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-GHOST", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(35));

    // An update in progress for an id never opened opens it.
    let rec = ends_after(
        "agent-sess-LV-UPDATE-ONLY",
        vec![
            ScriptedUpdate::ToolStatus("update-only".into(), ToolCallStatus::InProgress),
            ScriptedUpdate::Delay(minutes(40)),
            ScriptedUpdate::ToolStatus("update-only".into(), ToolCallStatus::Completed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-UPDATE-ONLY", None).await;
    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(40));
}

/// I1 test 4: Codex re-sends unchanged usage during provider retries.
#[tokio::test(start_paused = true)]
async fn repeated_identical_usage_is_not_activity() {
    let mut updates = vec![
        ScriptedUpdate::Text("working"),
        ScriptedUpdate::Usage(10, 100),
    ];
    for _ in 0..5 {
        updates.push(ScriptedUpdate::Delay(minutes(5)));
        updates.push(ScriptedUpdate::Usage(10, 100));
    }
    let rec = silent_after("agent-sess-LV-USAGE-SAME", updates).await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-USAGE-SAME", None).await;

    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(30));
}

/// I1 test 5.
#[tokio::test(start_paused = true)]
async fn changed_usage_totals_are_activity() {
    let mut updates = Vec::new();
    for used in 1..=4 {
        updates.push(ScriptedUpdate::Usage(used, 100));
        updates.push(ScriptedUpdate::Delay(minutes(20)));
    }
    let rec = ends_after("agent-sess-LV-USAGE-CHANGED", updates).await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-USAGE-CHANGED", None).await;

    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(80));
}

/// I1 test 6: Claude emits thought chunks with empty text.
#[tokio::test(start_paused = true)]
async fn empty_thought_chunks_are_activity() {
    let mut updates = Vec::new();
    for _ in 0..4 {
        updates.push(ScriptedUpdate::Thought(""));
        updates.push(ScriptedUpdate::Delay(minutes(20)));
    }
    let rec = ends_after("agent-sess-LV-THOUGHT", updates).await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-THOUGHT", None).await;

    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(80));
}

/// I1 test 7.
#[tokio::test(start_paused = true)]
async fn a_pending_permission_pauses_the_clock_until_it_resolves() {
    let rec = silent_after("agent-sess-LV-PERM", vec![]).await;
    rec.arm_permission(allow_reject_options()).await;
    let backend = connect_recording_with(rec.clone(), liveness_config())
        .await
        .with_policy(Arc::new(DeferPolicy))
        .with_permission_registry(PermissionRegistry::new())
        .with_permission_timeout_ms(40 * 60_000);

    let (terminal, elapsed) = liveness_turn(
        &backend,
        "bridge-LV-PERM",
        Some(turn_meta("ctx-lv-perm", 1, "op-lv-perm")),
    )
    .await;

    // Nobody answered: the raised permission timeout denied it at 40 minutes, and the
    // silence clock ran from there.
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(Some("r".to_string()))
    );
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(70));
}

/// I1 test 8, first two parts: the open set frees a slot on every close. 65 is one more
/// than `TurnProgress` tracks.
#[tokio::test(start_paused = true)]
async fn sixty_five_tools_pause_until_the_last_one_closes() {
    let ids = tool_ids("tool", 65);
    let opens = ids
        .iter()
        .map(|id| ScriptedUpdate::OpenTool(id.clone(), ToolCallStatus::InProgress));
    let closes = |ids: &[String]| {
        ids.iter()
            .map(|id| ScriptedUpdate::ToolStatus(id.clone(), ToolCallStatus::Completed))
            .collect::<Vec<_>>()
    };

    let mut all_closed: Vec<_> = opens.clone().collect();
    all_closed.push(ScriptedUpdate::Delay(minutes(10)));
    all_closed.extend(closes(&ids));
    let rec = silent_after("agent-sess-LV-65-CLOSED", all_closed).await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-65-CLOSED", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(40));

    let mut one_open: Vec<_> = opens.collect();
    one_open.push(ScriptedUpdate::Delay(minutes(10)));
    one_open.extend(closes(&ids[..64]));
    one_open.push(ScriptedUpdate::Delay(minutes(40)));
    one_open.extend(closes(&ids[64..]));
    let rec = ends_after("agent-sess-LV-65-ONE-OPEN", one_open).await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-65-ONE-OPEN", None).await;
    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(50));
}

/// I1 test 8, last part, at the production capacity: the 4097th tool call open at once
/// sets the sticky overflow, which is traced once and keeps the clock paused even after
/// every tool closes.
#[tokio::test(start_paused = true)]
async fn simultaneous_open_tools_past_the_capacity_overflow_sticky_and_fail_open() {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);
    let ids = tool_ids("wide", bridge_core::turn_liveness::MAX_OPEN_TOOL_CALLS + 1);
    let mut updates: Vec<_> = ids
        .iter()
        .map(|id| ScriptedUpdate::OpenTool(id.clone(), ToolCallStatus::Pending))
        .collect();
    updates.push(ScriptedUpdate::Delay(minutes(10)));
    updates.extend(
        ids.iter()
            .map(|id| ScriptedUpdate::ToolStatus(id.clone(), ToolCallStatus::Failed)),
    );
    updates.push(ScriptedUpdate::Delay(minutes(40)));
    let rec = ends_after("agent-sess-LV-OVERFLOW", updates).await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-OVERFLOW", None).await;

    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(50));
    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert_eq!(
        output.matches("acp.liveness_tool_set_overflow").count(),
        1,
        "{output}"
    );
}

/// I1 test 9.
#[tokio::test(start_paused = true)]
async fn agent_silence_cutoff_zero_never_trips() {
    let rec = ends_after(
        "agent-sess-LV-SILENCE-OFF",
        vec![ScriptedUpdate::Delay(minutes(90))],
    )
    .await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            liveness: agent_liveness(Some(0), None),
            ..liveness_config()
        },
    )
    .await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-SILENCE-OFF", None).await;

    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(90));
}

/// I1 test 10: the work cutoff fires whatever is open; a watched turn has none by default.
#[tokio::test(start_paused = true)]
async fn the_turn_work_cutoff_ends_a_turn_with_a_tool_open() {
    use bridge_core::turn_liveness::{TurnLivenessRequestV1, TurnLivenessValueV1};
    let tool_open = || {
        vec![ScriptedUpdate::OpenTool(
            "hung".into(),
            ToolCallStatus::InProgress,
        )]
    };

    // From the agent's `[agents.liveness]`.
    let rec = silent_after("agent-sess-LV-WORK-AGENT", tool_open()).await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            liveness: agent_liveness(None, Some(3_600)),
            ..liveness_config()
        },
    )
    .await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-WORK-AGENT", None).await;
    let diagnostic = assert_liveness_cutoff(&terminal, "acp.prompt.work_cutoff");
    assert!(
        diagnostic
            .causes()
            .iter()
            .any(|cause| cause == "ACP prompt ran for 3600s, its turn work cutoff"),
        "{:?}",
        diagnostic.causes()
    );
    assert_ended_at(elapsed, minutes(60));

    // From the turn's request, which beats the agent's value.
    let rec = silent_after("agent-sess-LV-WORK-REQUEST", tool_open()).await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            liveness: agent_liveness(None, Some(3_600)),
            ..liveness_config()
        },
    )
    .await;
    let (terminal, elapsed) = liveness_turn(
        &backend,
        "bridge-LV-WORK-REQUEST",
        Some(liveness_meta(TurnLivenessRequestV1 {
            work_cutoff: TurnLivenessValueV1::Ms(45 * 60_000),
            ..TurnLivenessRequestV1::default()
        })),
    )
    .await;
    assert_liveness_cutoff(&terminal, "acp.prompt.work_cutoff");
    assert_ended_at(elapsed, minutes(45));

    // The unwatched default.
    let rec = silent_after("agent-sess-LV-WORK-DEFAULT", tool_open()).await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-WORK-DEFAULT", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.work_cutoff");
    assert_ended_at(elapsed, minutes(120));

    // A watched turn runs past two hours.
    let rec = ends_after(
        "agent-sess-LV-WATCHED",
        vec![
            ScriptedUpdate::OpenTool("long".into(), ToolCallStatus::InProgress),
            ScriptedUpdate::Delay(minutes(150)),
            ScriptedUpdate::ToolStatus("long".into(), ToolCallStatus::Completed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(
        &backend,
        "bridge-LV-WATCHED",
        Some(liveness_meta(TurnLivenessRequestV1 {
            client_watching: true,
            ..TurnLivenessRequestV1::default()
        })),
    )
    .await;
    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(150));
}

/// I1 test 11 (alongside the unchanged watchdog tests above): an open tool pauses the
/// silence clock, not the legacy watchdog, which still ends the turn with its own code.
#[tokio::test(start_paused = true)]
async fn legacy_watchdog_is_not_paused_by_open_tools() {
    let rec = silent_after(
        "agent-sess-LV-LEGACY",
        vec![ScriptedUpdate::OpenTool(
            "running".into(),
            ToolCallStatus::InProgress,
        )],
    )
    .await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            watchdog: Some(bridge_core::domain::WatchdogConfig {
                idle_timeout: minutes(600),
                hard_wall_clock: minutes(10),
            }),
            ..liveness_config()
        },
    )
    .await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-LEGACY", None).await;

    assert_liveness_cutoff(&terminal, "acp.prompt.watchdog_timeout");
    assert_ended_at(elapsed, minutes(10));
}

/// I1 test 14: `TurnProgress` caps tool call ids at 2 KiB, so these two collide there.
#[tokio::test(start_paused = true)]
async fn raw_tool_ids_whose_capped_forms_collide_are_tracked_separately() {
    let shared = "c".repeat(RICH_CONTENT_CAP);
    let (first, second) = (format!("{shared}-first"), format!("{shared}-second"));
    assert_eq!(AcpBackend::cap(&first), AcpBackend::cap(&second));
    let rec = silent_after(
        "agent-sess-LV-CAPPED",
        vec![
            ScriptedUpdate::OpenTool(first.clone(), ToolCallStatus::InProgress),
            ScriptedUpdate::OpenTool(second.clone(), ToolCallStatus::InProgress),
            ScriptedUpdate::Delay(minutes(5)),
            ScriptedUpdate::ToolStatus(first, ToolCallStatus::Completed),
            ScriptedUpdate::Delay(minutes(40)),
            ScriptedUpdate::ToolStatus(second, ToolCallStatus::Completed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-CAPPED", None).await;

    // Closing the first kept the second open: the clock ran only after 45 minutes.
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(75));
}

/// I1 test 15.
#[tokio::test(start_paused = true)]
async fn two_pending_permissions_keep_the_clock_paused_until_both_resolve() {
    let rec = silent_after("agent-sess-LV-PERM-TWO", vec![]).await;
    rec.arm_permission(allow_reject_options()).await;
    *rec.permission_tool_ids.lock().await = vec!["perm-a", "perm-b"];
    let registry = PermissionRegistry::new();
    let backend = Arc::new(
        connect_recording_with(rec.clone(), liveness_config())
            .await
            .with_policy(Arc::new(DeferPolicy))
            .with_permission_registry(Arc::clone(&registry))
            .with_permission_timeout_ms(24 * 60 * 60_000),
    );
    let meta = turn_meta("ctx-lv-perm-two", 3, "op-lv-perm-two");
    let key = |request_id: &str| PermKey {
        context_id: meta.context_id.clone(),
        generation: meta.generation,
        op: meta.op.clone(),
        request_id: request_id.into(),
    };
    let approve = || PermissionResolution::Decided(PermitDecision::Approve { option_id: None });
    let turn = tokio::spawn({
        let backend = Arc::clone(&backend);
        let meta = meta.clone();
        async move { liveness_turn(&backend, "bridge-LV-PERM-TWO", Some(meta)).await }
    });

    tokio::time::sleep(minutes(10)).await;
    assert_eq!(registry.pending(&meta.context_id).len(), 2);
    assert!(registry.resolve(&key("perm-a"), approve()));
    tokio::time::sleep(minutes(40)).await;
    assert!(
        !turn.is_finished(),
        "one of two pending permissions keeps the clock paused"
    );
    assert!(registry.resolve(&key("perm-b"), approve()));

    let (terminal, elapsed) = turn.await.unwrap();
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(80));
}

/// I1 test 16: a close leaves the timer with no silence deadline it knew of; the
/// unpause notify makes it recompute one.
#[tokio::test(start_paused = true)]
async fn silence_after_the_last_tool_closes_trips_mid_turn() {
    let rec = silent_after(
        "agent-sess-LV-UNPAUSE",
        vec![
            ScriptedUpdate::OpenTool("build".into(), ToolCallStatus::Pending),
            ScriptedUpdate::Delay(minutes(40)),
            ScriptedUpdate::ToolStatus("build".into(), ToolCallStatus::Failed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-UNPAUSE", None).await;

    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(70));
}

/// I1 test 17: the usage key includes the optional cost.
#[tokio::test(start_paused = true)]
async fn usage_cost_changes_are_activity_and_repeats_are_not() {
    // A repeated `None` cost is unchanged.
    let rec = silent_after(
        "agent-sess-LV-COST-NONE",
        vec![
            ScriptedUpdate::UsageCost(10, 100, None),
            ScriptedUpdate::Delay(minutes(20)),
            ScriptedUpdate::UsageCost(10, 100, None),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-COST-NONE", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(30));

    // `None` -> `Some` counts, a currency-only change counts, a repeat does not.
    let rec = silent_after(
        "agent-sess-LV-COST-SOME",
        vec![
            ScriptedUpdate::UsageCost(10, 100, None),
            ScriptedUpdate::Delay(minutes(20)),
            ScriptedUpdate::UsageCost(10, 100, Some((0.5, "USD"))),
            ScriptedUpdate::Delay(minutes(20)),
            ScriptedUpdate::UsageCost(10, 100, Some((0.5, "EUR"))),
            ScriptedUpdate::Delay(minutes(20)),
            ScriptedUpdate::UsageCost(10, 100, Some((0.5, "EUR"))),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-COST-SOME", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(70));
}

/// I1 test 19 (backend half): the request every workflow turn stages until I2 maps the
/// frozen workflow controls leaves the turn unbounded here.
#[tokio::test(start_paused = true)]
async fn a_turn_requesting_silence_and_work_off_runs_unbounded() {
    use bridge_core::turn_liveness::{TurnLivenessRequestV1, TurnLivenessValueV1};
    let rec = ends_after(
        "agent-sess-LV-WORKFLOW",
        vec![ScriptedUpdate::Delay(minutes(150))],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(
        &backend,
        "bridge-LV-WORKFLOW",
        Some(liveness_meta(TurnLivenessRequestV1 {
            silence: TurnLivenessValueV1::Off,
            work_cutoff: TurnLivenessValueV1::Off,
            ..TurnLivenessRequestV1::default()
        })),
    )
    .await;

    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(150));
}

/// I1 test 21: the open set is keyed by the raw id's digest, not its display preview.
#[tokio::test(start_paused = true)]
async fn long_raw_tool_ids_sharing_a_preview_are_tracked_separately() {
    let preview = "p".repeat(bridge_core::turn_liveness::TOOL_ID_PREVIEW_MAX_BYTES);
    let (first, second) = (
        format!("{preview}{}", "a".repeat(256 * 1024)),
        format!("{preview}{}", "b".repeat(256 * 1024)),
    );
    let rec = silent_after(
        "agent-sess-LV-PREVIEW",
        vec![
            ScriptedUpdate::OpenTool(first.clone(), ToolCallStatus::InProgress),
            ScriptedUpdate::OpenTool(second.clone(), ToolCallStatus::InProgress),
            ScriptedUpdate::Delay(minutes(5)),
            ScriptedUpdate::ToolStatus(second, ToolCallStatus::Completed),
            ScriptedUpdate::Delay(minutes(40)),
            ScriptedUpdate::ToolStatus(first, ToolCallStatus::Completed),
        ],
    )
    .await;
    let backend = connect_recording_with(rec, liveness_config()).await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-PREVIEW", None).await;

    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(75));
}

/// I1 test 22: deadlines due at the same instant end the turn by the fixed priority,
/// legacy watchdog, then work cutoff, then silence.
#[tokio::test(start_paused = true)]
async fn equal_instant_deadlines_report_the_fixed_priority_cause() {
    // Legacy wall clock and default silence, both at 30 minutes.
    let rec = silent_after("agent-sess-LV-TIE-LEGACY", vec![]).await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            watchdog: Some(bridge_core::domain::WatchdogConfig {
                idle_timeout: minutes(600),
                hard_wall_clock: minutes(30),
            }),
            liveness: agent_liveness(None, Some(30 * 60)),
            ..liveness_config()
        },
    )
    .await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-TIE-LEGACY", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.watchdog_timeout");
    assert_ended_at(elapsed, minutes(30));

    // Work cutoff and silence, both at 30 minutes.
    let rec = silent_after("agent-sess-LV-TIE-WORK", vec![]).await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            liveness: agent_liveness(None, Some(30 * 60)),
            ..liveness_config()
        },
    )
    .await;
    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-TIE-WORK", None).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.work_cutoff");
    assert_ended_at(elapsed, minutes(30));
}

/// I1 review round 1, finding 3: the timer cached the legacy wall clock as its legacy wake
/// before the first activity, which then brought the legacy idle bound forward to the same
/// instant as silence. The watchdog still comes first.
#[tokio::test(start_paused = true)]
async fn a_legacy_idle_bound_brought_forward_by_activity_keeps_its_priority() {
    let rec = silent_after(
        "agent-sess-LV-TIE-IDLE",
        vec![
            ScriptedUpdate::Delay(minutes(1)),
            ScriptedUpdate::Text("started"),
        ],
    )
    .await;
    let backend = connect_recording_with(
        rec,
        AcpConfig {
            watchdog: Some(bridge_core::domain::WatchdogConfig {
                idle_timeout: minutes(30),
                hard_wall_clock: minutes(120),
            }),
            ..liveness_config()
        },
    )
    .await;

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-TIE-IDLE", None).await;

    assert_liveness_cutoff(&terminal, "acp.prompt.watchdog_timeout");
    assert_ended_at(elapsed, minutes(31));
}

/// Holds the first record of one transition until released, and checks the transition
/// grammar of every record it lets through.
struct BlockOnTransition {
    phase: DiagnosticPhase,
    status: PhaseStatus,
    blocked: AtomicBool,
    entered: Notify,
    release: Notify,
    grammar: bridge_core::diagnostics::NoopDiagnosticObserver,
    /// Every transition the grammar accepted, in order, with its failure code.
    accepted: StdMutex<Vec<(DiagnosticPhase, PhaseStatus, Option<String>)>>,
}

impl BlockOnTransition {
    fn new(phase: DiagnosticPhase, status: PhaseStatus) -> Arc<Self> {
        Arc::new(Self {
            phase,
            status,
            blocked: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
            grammar: bridge_core::diagnostics::NoopDiagnosticObserver::default(),
            accepted: StdMutex::new(Vec::new()),
        })
    }

    /// The accepted prompt transitions: those of `PromptStart` and `PromptStream`.
    fn accepted_prompt_transitions(&self) -> Vec<(DiagnosticPhase, PhaseStatus, Option<String>)> {
        self.accepted
            .lock()
            .unwrap()
            .iter()
            .filter(|(phase, _, _)| {
                matches!(
                    phase,
                    DiagnosticPhase::PromptStart | DiagnosticPhase::PromptStream
                )
            })
            .cloned()
            .collect()
    }
}

#[async_trait::async_trait]
impl DiagnosticObserver for BlockOnTransition {
    async fn record(
        &self,
        event: bridge_core::diagnostics::DiagnosticEvent,
    ) -> Result<(), BridgeError> {
        let transition = event.transition();
        if transition.phase() == self.phase
            && transition.status() == self.status
            && !self.blocked.swap(true, Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let accepted = (
            transition.phase(),
            transition.status(),
            event
                .failure()
                .map(|failure| failure.code().as_str().to_owned()),
        );
        self.grammar.record(event).await?;
        self.accepted.lock().unwrap().push(accepted);
        Ok(())
    }
}

/// The `Done` stop reason or the failure that ends `stream`.
async fn stream_terminal(stream: &mut BackendStream) -> Result<String, BridgeError> {
    loop {
        match stream.next().await {
            Some(Ok(Update::Done { stop_reason, .. })) => break Ok(stop_reason),
            Some(Ok(_)) => {}
            Some(Err(error)) => break Err(error),
            None => panic!("the turn ended without a terminal"),
        }
    }
}

/// I1 review round 1, finding 2: a cutoff that falls due while the start of the stream is
/// still being recorded cancels the turn at the cutoff. The held records are finished after
/// that, before the terminal transition.
#[tokio::test(start_paused = true)]
async fn a_cutoff_cancels_a_turn_whose_start_is_still_being_recorded() {
    let rec = silent_after("agent-sess-LV-RECORDING", vec![]).await;
    let backend = connect_recording_with(rec.clone(), liveness_config()).await;
    let observer = BlockOnTransition::new(DiagnosticPhase::PromptStart, PhaseStatus::Completed);
    let start = tokio::time::Instant::now();
    let mut stream = backend
        .prompt_with_observers(
            &bkey("bridge-LV-RECORDING"),
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
        .unwrap();
    tokio::time::timeout(minutes(1), observer.entered.notified())
        .await
        .expect("the driver must record the start of the stream");

    tokio::time::timeout(minutes(31), rec.cancel_seen.notified())
        .await
        .expect("the silence cutoff must cancel the turn while its start is being recorded");
    assert_ended_at(start.elapsed(), minutes(30));
    assert_eq!(
        rec.cancels.lock().await.as_slice(),
        &["agent-sess-LV-RECORDING"]
    );

    observer.release.notify_one();
    let terminal = stream_terminal(&mut stream).await;
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
}

/// I1 review round 1, finding 2, edge: a turn the agent has already finished completes when
/// its records are released just before the cutoff, and stays completed when the cutoff
/// falls due while they are still held, as long as they finish within
/// `PENDING_START_RECORDS_WAIT` of it (review round 2).
#[tokio::test(start_paused = true)]
async fn a_finished_turn_whose_start_is_still_being_recorded_completes() {
    for (minted_id, key, release_at) in [
        (
            "agent-sess-LV-RECORDED-EARLY",
            "bridge-LV-RECORDED-EARLY",
            minutes(30) - Duration::from_secs(1),
        ),
        (
            "agent-sess-LV-RECORDED-LATE",
            "bridge-LV-RECORDED-LATE",
            minutes(30) + PENDING_START_RECORDS_WAIT - Duration::from_secs(1),
        ),
    ] {
        let rec = ends_after(minted_id, vec![ScriptedUpdate::Delay(minutes(20))]).await;
        let backend = connect_recording_with(rec.clone(), liveness_config()).await;
        let observer = BlockOnTransition::new(DiagnosticPhase::PromptStart, PhaseStatus::Completed);
        let start = tokio::time::Instant::now();
        let mut stream = backend
            .prompt_with_observers(
                &bkey(key),
                vec![],
                BackendObservers::diagnostic_only(observer.clone()),
            )
            .await
            .unwrap();

        tokio::time::sleep_until(start + release_at).await;
        observer.release.notify_one();
        let terminal = stream_terminal(&mut stream).await;

        assert_completed(&terminal);
        assert_ended_at(start.elapsed(), release_at);
        assert!(rec.cancels.lock().await.is_empty(), "{key}");
    }
}

/// Opens a turn on `key` whose lifecycle records go to a fresh observer that holds the
/// turn's `PromptStart` `Completed` record until released.
async fn turn_with_held_start_records(
    backend: &AcpBackend,
    key: &str,
) -> (BackendStream, Arc<BlockOnTransition>) {
    let observer = BlockOnTransition::new(DiagnosticPhase::PromptStart, PhaseStatus::Completed);
    let stream = backend
        .prompt_with_observers(
            &bkey(key),
            vec![],
            BackendObservers::diagnostic_only(observer.clone()),
        )
        .await
        .unwrap();
    (stream, observer)
}

/// Waits until `observer` has accepted `count` prompt transitions, and returns them.
async fn accepted_prompt_transitions(
    observer: &BlockOnTransition,
    count: usize,
) -> Vec<(DiagnosticPhase, PhaseStatus, Option<String>)> {
    tokio::time::timeout(minutes(1), async {
        loop {
            let accepted = observer.accepted_prompt_transitions();
            if accepted.len() >= count {
                break accepted;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the observer accepted {:?}",
            observer.accepted_prompt_transitions()
        )
    })
}

/// The prompt transitions of a turn that failed with `code`, as the turn records them.
fn failed_prompt_transitions(code: &str) -> Vec<(DiagnosticPhase, PhaseStatus, Option<String>)> {
    vec![
        (DiagnosticPhase::PromptStart, PhaseStatus::Started, None),
        (DiagnosticPhase::PromptStart, PhaseStatus::Completed, None),
        (DiagnosticPhase::PromptStream, PhaseStatus::Started, None),
        (
            DiagnosticPhase::PromptStream,
            PhaseStatus::Failed,
            Some(code.to_owned()),
        ),
    ]
}

/// I1 review round 2: the start records of a turn that its silence cutoff ends never
/// finish. The turn still ends with its cutoff and a terminal, `PENDING_START_RECORDS_WAIT`
/// after its cancel settled, and its session takes the next prompt. The records are traced
/// as detached, then as abandoned once the detached flight runs out its bound; the observer
/// accepts nothing after the record it is stuck on.
#[tokio::test(start_paused = true)]
async fn a_cutoff_ends_a_turn_whose_start_records_never_finish() {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);
    let traced = |event: &str| {
        String::from_utf8(bytes.lock().unwrap().clone())
            .unwrap()
            .matches(event)
            .count()
    };
    let rec = silent_after("agent-sess-LV-STALLED", vec![]).await;
    let backend = connect_recording_with(rec.clone(), liveness_config()).await;
    let start = tokio::time::Instant::now();
    let (mut stream, observer) = turn_with_held_start_records(&backend, "bridge-LV-STALLED").await;

    let terminal = tokio::time::timeout(minutes(32), stream_terminal(&mut stream))
        .await
        .expect("the silence cutoff must end the turn although its start is never recorded");

    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(start.elapsed(), minutes(30) + PENDING_START_RECORDS_WAIT);
    assert!(
        stream.next().await.is_none(),
        "the terminal is the last item"
    );
    assert_eq!(
        rec.cancels.lock().await.as_slice(),
        &["agent-sess-LV-STALLED"]
    );
    assert_eq!(traced("acp.prompt.start_records_detached"), 1);

    // The turn released its session's turn lock: the next prompt on the session runs.
    rec.wait_cancel_before_respond
        .store(false, Ordering::SeqCst);
    rec.set_stop_reason(StopReason::EndTurn).await;
    let (terminal, _) = tokio::time::timeout(
        minutes(1),
        liveness_turn(&backend, "bridge-LV-STALLED", None),
    )
    .await
    .expect("the next prompt on the session must not stay locked");
    assert_completed(&terminal);

    tokio::time::sleep(DETACHED_START_RECORDS_BOUND + Duration::from_secs(1)).await;
    assert_eq!(traced("acp.prompt.detached_start_records_abandoned"), 1);
    assert_eq!(traced("acp.prompt.detached_start_records_recorded"), 0);
    assert_eq!(
        observer.accepted_prompt_transitions(),
        [(DiagnosticPhase::PromptStart, PhaseStatus::Started, None)]
    );
}

/// I1 review round 2: start records a cutoff's turn left pending finish after the turn, in
/// the detached flight, which then records the turn's failure after them: the observer
/// accepts the turn's transitions in the order the turn records them when it waits.
#[tokio::test(start_paused = true)]
async fn start_records_a_cutoff_left_pending_finish_in_order_after_the_turn() {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let dispatch = test_trace_dispatch(bytes.clone());
    let _trace = tracing::dispatcher::set_default(&dispatch);
    let rec = silent_after("agent-sess-LV-LAGGING", vec![]).await;
    let backend = connect_recording_with(rec.clone(), liveness_config()).await;
    let (mut stream, observer) = turn_with_held_start_records(&backend, "bridge-LV-LAGGING").await;

    let terminal = tokio::time::timeout(minutes(32), stream_terminal(&mut stream))
        .await
        .expect("the silence cutoff must end the turn although its start is not recorded");
    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    tokio::time::sleep(minutes(1)).await;
    observer.release.notify_one();

    assert_eq!(
        accepted_prompt_transitions(&observer, 4).await,
        failed_prompt_transitions("acp.prompt.silence_cutoff")
    );
    let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert_eq!(
        output
            .matches("acp.prompt.detached_start_records_recorded")
            .count(),
        1,
        "{output}"
    );
}

/// I1 review round 2, edge: a turn the agent has already finished cannot report its
/// completion while the start of its stream is not recorded. When those records are still
/// held `PENDING_START_RECORDS_WAIT` after the cutoff, the turn fails with
/// `acp.prompt.start_records_pending`, sends no cancel, and the detached flight records that
/// failure after the start records once they are released.
#[tokio::test(start_paused = true)]
async fn a_finished_turn_whose_start_records_stay_pending_fails() {
    let rec = ends_after(
        "agent-sess-LV-RECORDS-PENDING",
        vec![ScriptedUpdate::Delay(minutes(20))],
    )
    .await;
    let backend = connect_recording_with(rec.clone(), liveness_config()).await;
    let start = tokio::time::Instant::now();
    let (mut stream, observer) =
        turn_with_held_start_records(&backend, "bridge-LV-RECORDS-PENDING").await;

    let terminal = tokio::time::timeout(minutes(32), stream_terminal(&mut stream))
        .await
        .expect("a finished turn must not wait on its start records past the bound");

    let Err(error) = &terminal else {
        panic!("expected acp.prompt.start_records_pending, the turn ended {terminal:?}");
    };
    let diagnostic = assert_agent_failure(
        error,
        DiagnosticPhase::PromptStream,
        DiagnosticFailureClass::Persistence,
        true,
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.prompt.start_records_pending"
    );
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
    assert_ended_at(start.elapsed(), minutes(30) + PENDING_START_RECORDS_WAIT);
    assert!(rec.cancels.lock().await.is_empty());

    observer.release.notify_one();
    assert_eq!(
        accepted_prompt_transitions(&observer, 4).await,
        failed_prompt_transitions("acp.prompt.start_records_pending")
    );
}

/// A container for `backend` whose reap is a no-op, so `backend.reaped` marks an
/// escalation on the in-process transport.
fn with_noop_container(backend: &mut AcpBackend) {
    backend.container_reap = Some(ReapController::from_legacy(
        "docker",
        "a2a-ro-liveness",
        Arc::new(|_runtime, _name| {}),
    ));
}

/// I1 review round 1, finding 1: a turn whose agent ignores its silence or work cutoff's
/// cancel ends with its own failure, but the shared process is not terminated while another
/// session's turn runs a tool on it. The connection is fenced, so the timed-out session
/// accepts no new prompt; the sibling completes; then the process is terminated.
#[tokio::test(start_paused = true)]
async fn an_ignored_cutoff_cancel_defers_termination_while_a_sibling_turn_runs() {
    use bridge_core::turn_liveness::{TurnLivenessRequestV1, TurnLivenessValueV1};
    sibling_outlives_an_ignored_cutoff(
        "agent-sess-LV-SIBLING-SILENT",
        vec![ScriptedUpdate::Hang],
        None,
        None,
        "acp.prompt.silence_cutoff",
    )
    .await;
    sibling_outlives_an_ignored_cutoff(
        "agent-sess-LV-SIBLING-WORK",
        vec![
            ScriptedUpdate::OpenTool("hung".into(), ToolCallStatus::InProgress),
            ScriptedUpdate::Hang,
        ],
        Some(liveness_meta(TurnLivenessRequestV1 {
            work_cutoff: TurnLivenessValueV1::Ms(30 * 60_000),
            ..TurnLivenessRequestV1::default()
        })),
        None,
        "acp.prompt.work_cutoff",
    )
    .await;
}

/// I1 review round 2: as above, with the timed-out turn's start records never finishing.
/// The turn still ends, `PENDING_START_RECORDS_WAIT` after its cancel grace, and remains
/// the owner that terminates the shared process once the sibling's turn has ended.
#[tokio::test(start_paused = true)]
async fn a_deferred_termination_survives_start_records_that_never_finish() {
    sibling_outlives_an_ignored_cutoff(
        "agent-sess-LV-SIBLING-STALLED",
        vec![ScriptedUpdate::Hang],
        None,
        Some(BlockOnTransition::new(
            DiagnosticPhase::PromptStart,
            PhaseStatus::Completed,
        )),
        "acp.prompt.silence_cutoff",
    )
    .await;
}

/// One session's turn runs `timed_out_script` under `timed_out_meta` and reaches `code` at
/// 30 minutes, ignoring the cancel; a sibling session on the same connection holds a tool
/// open until 40 minutes. With `held_start_records`, the timed-out turn records its
/// lifecycle there and that observer is never released.
async fn sibling_outlives_an_ignored_cutoff(
    minted_id: &'static str,
    timed_out_script: Vec<ScriptedUpdate>,
    timed_out_meta: Option<bridge_core::permission::TurnMeta>,
    held_start_records: Option<Arc<BlockOnTransition>>,
    code: &str,
) {
    let records_wait = match held_start_records {
        Some(_) => PENDING_START_RECORDS_WAIT,
        None => Duration::ZERO,
    };
    let rec = Recorder::new(minted_id);
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let mut backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: minutes(1),
            ..liveness_config()
        },
    )
    .await;
    with_noop_container(&mut backend);
    let backend = Arc::new(backend);
    let process = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");
    let observed = process.clone();
    *backend.supervised.lock().unwrap() = Some(process);
    let process_open = || {
        matches!(
            observed.flight_state().unwrap(),
            bridge_core::resource_flight::ResourceFlightStateV1::Open {}
        ) && !backend.reaped.load(Ordering::SeqCst)
    };
    let (timed_out, sibling) = (format!("{minted_id}-A"), format!("{minted_id}-B"));
    backend.ensure_session(&bkey(&timed_out)).await.unwrap();
    backend.ensure_session(&bkey(&sibling)).await.unwrap();
    rec.session_updates.lock().await.extend([
        (format!("{minted_id}-1"), timed_out_script),
        (
            format!("{minted_id}-2"),
            vec![
                ScriptedUpdate::OpenTool("cargo-test".into(), ToolCallStatus::InProgress),
                ScriptedUpdate::Delay(minutes(40)),
                ScriptedUpdate::ToolStatus("cargo-test".into(), ToolCallStatus::Completed),
            ],
        ),
    ]);
    let start = tokio::time::Instant::now();
    let turn = |key: String, meta, observer: Option<Arc<dyn DiagnosticObserver>>| {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { liveness_turn_with(&backend, &key, meta, observer).await })
    };
    let timed_out_turn = turn(
        timed_out.clone(),
        timed_out_meta,
        held_start_records.map(|observer| observer as Arc<dyn DiagnosticObserver>),
    );
    let sibling_turn = turn(sibling, None, None);

    // Past the cutoff (30 min) and the cancel grace (1 min).
    tokio::time::sleep_until(start + minutes(32)).await;
    assert!(!sibling_turn.is_finished());
    assert!(
        process_open(),
        "the shared process must not be terminated while the sibling's tool runs"
    );
    let (terminal, elapsed) = timed_out_turn.await.unwrap();
    assert_liveness_cutoff(&terminal, code);
    assert_ended_at(elapsed, minutes(31) + records_wait);
    let refused = match backend.prompt(&bkey(&timed_out), vec![]).await {
        Err(error) => error,
        Ok(_) => panic!("the timed-out session must accept no new prompt"),
    };
    let diagnostic = assert_agent_failure(
        &refused,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.prompt_start.connection_terminated"
    );
    tokio::time::sleep_until(start + minutes(39)).await;
    assert!(process_open());

    let (terminal, elapsed) = sibling_turn.await.unwrap();
    assert_completed(&terminal);
    assert_ended_at(elapsed, minutes(40));
    assert_eq!(
        rec.cancels.lock().await.as_slice(),
        &[format!("{minted_id}-1")],
        "only the timed-out turn is cancelled"
    );
    assert_eq!(
        rec.prompt_log.lock().await.as_slice(),
        &["start", "start", "end"]
    );
    tokio::time::timeout(minutes(1), async {
        while !(backend.reaped.load(Ordering::SeqCst)
            && matches!(
                observed.flight_state().unwrap(),
                bridge_core::resource_flight::ResourceFlightStateV1::Settled { .. }
            ))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the process is terminated once no sibling turn is live");
}

/// I1 review round 1, finding 1, negative: with no other turn live, an ignored cutoff
/// cancel still terminates the shared process before the failure is reported. The
/// in-process transport has no agent process here; the container reap marks the
/// escalation.
#[tokio::test(start_paused = true)]
async fn an_ignored_cutoff_cancel_terminates_the_process_when_no_sibling_runs() {
    let rec = Recorder::new("agent-sess-LV-ALONE");
    rec.set_updates(vec![ScriptedUpdate::Hang]).await;
    let mut backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: minutes(1),
            ..liveness_config()
        },
    )
    .await;
    with_noop_container(&mut backend);

    let (terminal, elapsed) = liveness_turn(&backend, "bridge-LV-ALONE", None).await;

    assert_liveness_cutoff(&terminal, "acp.prompt.silence_cutoff");
    assert_ended_at(elapsed, minutes(31));
    assert!(backend.unavailable.load(Ordering::SeqCst));
    assert!(
        backend.reaped.load(Ordering::SeqCst),
        "the process is terminated before the failure is reported"
    );
    assert_eq!(
        rec.cancels.lock().await.as_slice(),
        &["agent-sess-LV-ALONE"]
    );
}

/// A turn alone on a real agent process whose agent ignores its cutoff's cancel: the bridge
/// terminates the process from inside the turn, which takes the child, and the turn still
/// ends with its own failure. The driver's child probe, and the coordinator's after the
/// turn, find no child and read `Unknown` instead of panicking. The legacy watchdog shares
/// the escalation and the probe.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_agent_process_the_bridge_terminated_reports_its_failure() {
    use bridge_core::turn_liveness::{TurnLivenessRequestV1, TurnLivenessValueV1};
    terminated_turn_reports_its_failure(
        "agent-sess-LV-TERMINATED-SILENT",
        vec![ScriptedUpdate::Hang],
        None,
        None,
        "acp.prompt.silence_cutoff",
        minutes(31),
    )
    .await;
    terminated_turn_reports_its_failure(
        "agent-sess-LV-TERMINATED-WORK",
        vec![
            ScriptedUpdate::OpenTool("hung".into(), ToolCallStatus::InProgress),
            ScriptedUpdate::Hang,
        ],
        Some(liveness_meta(TurnLivenessRequestV1 {
            work_cutoff: TurnLivenessValueV1::Ms(30 * 60_000),
            ..TurnLivenessRequestV1::default()
        })),
        None,
        "acp.prompt.work_cutoff",
        minutes(31),
    )
    .await;
    terminated_turn_reports_its_failure(
        "agent-sess-LV-TERMINATED-WATCHDOG",
        vec![ScriptedUpdate::Hang],
        None,
        Some(bridge_core::domain::WatchdogConfig {
            idle_timeout: minutes(5),
            hard_wall_clock: minutes(10),
        }),
        "acp.prompt.watchdog_timeout",
        minutes(11),
    )
    .await;
}

/// One turn runs `script` on a backend whose agent process is a real `/bin/cat`, ignores
/// the cancel of the bound that fires, and ends with `code` at `ended_at`.
async fn terminated_turn_reports_its_failure(
    minted_id: &'static str,
    script: Vec<ScriptedUpdate>,
    meta: Option<bridge_core::permission::TurnMeta>,
    watchdog: Option<bridge_core::domain::WatchdogConfig>,
    code: &str,
    ended_at: Duration,
) {
    let rec = Recorder::new(minted_id);
    rec.set_updates(script).await;
    let backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: minutes(1),
            watchdog,
            ..liveness_config()
        },
    )
    .await;
    let process = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");
    let observed = process.clone();
    *backend.supervised.lock().unwrap() = Some(process);
    assert_eq!(
        backend.bridge_owned_acp_child_liveness(),
        bridge_core::terminal_evidence::AcpChildLiveness::Live
    );

    let (terminal, elapsed) = liveness_turn(&backend, &format!("bridge-{minted_id}"), meta).await;

    assert_liveness_cutoff(&terminal, code);
    assert_ended_at(elapsed, ended_at);
    assert_eq!(rec.cancels.lock().await.as_slice(), &[minted_id]);
    assert!(
        matches!(
            observed.flight_state().unwrap(),
            bridge_core::resource_flight::ResourceFlightStateV1::Settled { .. }
        ),
        "the bridge terminates the agent process before the failure is reported"
    );
    assert!(backend.unavailable.load(Ordering::SeqCst));
    assert_eq!(
        backend.bridge_owned_acp_child_liveness(),
        bridge_core::terminal_evidence::AcpChildLiveness::Unknown
    );
}

// ── Activity liveness I3: the heartbeat board ───────────────────────────

fn board_config(board: &Arc<TurnLivenessBoard>, agent: &str) -> AcpConfig {
    AcpConfig {
        agent_id: agent.into(),
        liveness_board: Some(Arc::clone(board)),
        ..liveness_config()
    }
}

fn observed_request(observer_key: &str, client_watching: bool) -> TurnLivenessRequestV1 {
    TurnLivenessRequestV1 {
        client_watching,
        observer_key: Some(observer_key.into()),
        ..TurnLivenessRequestV1::default()
    }
}

/// Wait on the virtual clock until `key` holds `count` turns.
async fn board_settles(board: &TurnLivenessBoard, key: &str, count: usize) {
    tokio::time::timeout(minutes(5), async {
        while board.snapshot(key).len() != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{key} never held {count} turns"));
}

async fn drain_to_done(stream: &mut BackendStream) {
    loop {
        match stream.next().await {
            Some(Ok(Update::Done { .. })) => return,
            Some(Ok(_)) => {}
            other => panic!("the turn ended without Done: {other:?}"),
        }
    }
}

/// I3: two fan-out turns run under one observer key. The one that finishes leaves the
/// board exactly, the one whose consumer goes away is cancelled at the agent and leaves
/// too, and the board is empty after both.
#[tokio::test(start_paused = true)]
async fn board_tracks_fan_out_turns_and_drops_each_on_its_own_exit() {
    let board = Arc::new(TurnLivenessBoard::default());
    let finishing = ends_after(
        "agent-sess-BOARD-A",
        vec![
            ScriptedUpdate::OpenTool("build".into(), ToolCallStatus::InProgress),
            ScriptedUpdate::Delay(minutes(10)),
            ScriptedUpdate::ToolStatus("build".into(), ToolCallStatus::Completed),
        ],
    )
    .await;
    let abandoned = silent_after(
        "agent-sess-BOARD-B",
        vec![ScriptedUpdate::OpenTool(
            "lint".into(),
            ToolCallStatus::InProgress,
        )],
    )
    .await;
    let first = connect_recording_with(finishing, board_config(&board, "codex")).await;
    let second = connect_recording_with(abandoned.clone(), board_config(&board, "claude")).await;
    let meta_a = TurnMeta {
        liveness: observed_request("exec-fanout", false),
        ..turn_meta("ctx-board-a", 1, "op-board-a")
    };
    let meta_b = TurnMeta {
        liveness: observed_request("exec-fanout", false),
        ..turn_meta("ctx-board-b", 2, "op-board-b")
    };
    first
        .configure_turn(&bkey("bridge-BOARD-A"), meta_a.clone())
        .await;
    second
        .configure_turn(&bkey("bridge-BOARD-B"), meta_b.clone())
        .await;

    let mut finishing_stream = first.prompt(&bkey("bridge-BOARD-A"), vec![]).await.unwrap();
    let abandoned_stream = second
        .prompt(&bkey("bridge-BOARD-B"), vec![])
        .await
        .unwrap();
    tokio::time::sleep(minutes(1)).await;

    let turns = board.snapshot("exec-fanout");
    assert_eq!(
        turns
            .iter()
            .map(|turn| (turn.turn_id.as_str(), turn.agent.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (meta_a.turn_id.as_str(), "codex"),
            (meta_b.turn_id.as_str(), "claude")
        ]
    );
    for turn in &turns {
        assert_eq!(turn.open_tool_count, 1);
        assert_eq!(turn.open_tools[0].title, "cargo test");
        assert_eq!(turn.open_tools[0].kind, "execute");
        assert!(turn.paused);
    }
    assert!(board.snapshot("attempt-fanout").is_empty());

    drain_to_done(&mut finishing_stream).await;
    let turns = board.snapshot("exec-fanout");
    assert_eq!(turns.len(), 1, "exactly the finished turn left");
    assert_eq!(turns[0].turn_id, meta_b.turn_id.as_str());

    drop(abandoned_stream);
    tokio::time::timeout(minutes(1), abandoned.cancel_seen.notified())
        .await
        .expect("the abandoned turn is cancelled at the agent");
    assert_eq!(
        abandoned.cancels.lock().await.as_slice(),
        &["agent-sess-BOARD-B"]
    );
    board_settles(&board, "exec-fanout", 0).await;
    assert_eq!(board.turn_count(), 0);
}

/// I3: a watched turn has no turn work cutoff by default while an unwatched one keeps 2 h,
/// and a watched turn whose consumer goes away is cancelled at the agent
/// (`session/cancel`). The served unary path drops its stream when its client disconnects
/// (`bridge-a2a-inbound`), so the watched turn dies with its client.
#[tokio::test(start_paused = true)]
async fn a_watched_turn_has_no_default_work_cutoff_and_is_cancelled_when_its_consumer_leaves() {
    let board = Arc::new(TurnLivenessBoard::default());
    let watched = silent_after(
        "agent-sess-WATCHED",
        vec![ScriptedUpdate::OpenTool(
            "test".into(),
            ToolCallStatus::InProgress,
        )],
    )
    .await;
    let backend = connect_recording_with(watched.clone(), board_config(&board, "codex")).await;
    backend
        .configure_turn_liveness(
            &bkey("bridge-WATCHED"),
            observed_request("task-watched", true),
        )
        .await;
    let stream = backend
        .prompt(&bkey("bridge-WATCHED"), vec![])
        .await
        .unwrap();
    tokio::time::sleep(minutes(1)).await;

    let turns = board.snapshot("task-watched");
    assert_eq!(turns.len(), 1);
    assert_eq!(
        turns[0].work_cutoff_ms, None,
        "a watched turn has no work cutoff"
    );
    assert_eq!(
        turns[0].silence_cutoff_ms,
        Some(bridge_core::turn_liveness::DEFAULT_SILENCE_CUTOFF_MS)
    );
    assert_eq!(turns[0].open_tools[0].title, "cargo test");

    drop(stream);
    tokio::time::timeout(minutes(1), watched.cancel_seen.notified())
        .await
        .expect("the watched turn is cancelled when its consumer leaves");
    assert_eq!(
        watched.cancels.lock().await.as_slice(),
        &["agent-sess-WATCHED"]
    );
    board_settles(&board, "task-watched", 0).await;

    let unwatched = silent_after("agent-sess-UNWATCHED", vec![]).await;
    let backend = connect_recording_with(unwatched, board_config(&board, "codex")).await;
    backend
        .configure_turn_liveness(
            &bkey("bridge-UNWATCHED"),
            observed_request("task-unwatched", false),
        )
        .await;
    let _stream = backend
        .prompt(&bkey("bridge-UNWATCHED"), vec![])
        .await
        .unwrap();
    tokio::time::sleep(minutes(1)).await;
    assert_eq!(
        board.snapshot("task-unwatched")[0].work_cutoff_ms,
        Some(bridge_core::execution_policy::DEFAULT_WORK_CUTOFF_MS),
        "an unwatched turn keeps the 2 h work cutoff"
    );
}

/// I3: a staged `TurnMeta`'s request wins over a liveness-only request staged beside it,
/// which is consumed with it rather than leaking into a later turn; a turn with no
/// observer key registers nothing.
#[tokio::test(start_paused = true)]
async fn turn_meta_liveness_wins_and_a_staged_request_never_leaks() {
    let board = Arc::new(TurnLivenessBoard::default());
    let rec = ends_after("agent-sess-STAGED", vec![ScriptedUpdate::Delay(minutes(2))]).await;
    let backend = connect_recording_with(rec, board_config(&board, "codex")).await;
    let key = bkey("bridge-STAGED");

    backend
        .configure_turn_liveness(&key, observed_request("stale", true))
        .await;
    backend
        .configure_turn(
            &key,
            TurnMeta {
                liveness: observed_request("fresh", false),
                ..turn_meta("ctx-staged", 1, "op-staged")
            },
        )
        .await;
    let mut stream = backend.prompt(&key, vec![]).await.unwrap();
    tokio::time::sleep(minutes(1)).await;
    assert!(board.snapshot("stale").is_empty());
    assert_eq!(
        board.snapshot("fresh")[0].work_cutoff_ms,
        Some(bridge_core::execution_policy::DEFAULT_WORK_CUTOFF_MS)
    );
    drain_to_done(&mut stream).await;

    let mut stream = backend.prompt(&key, vec![]).await.unwrap();
    tokio::time::sleep(minutes(1)).await;
    assert_eq!(board.turn_count(), 0, "an unstaged turn registers nothing");
    drain_to_done(&mut stream).await;
}

// ── Task 5: reverse session/request_permission handler ─────────────────────

#[tokio::test]
async fn permission_auto_approved_selects_allow_once() {
    // The agent issues `session/request_permission` mid-turn with options
    // [{a, allow_once}, {r, reject_once}]. The default auto-approve policy
    // must make the backend reply Selected{optionId:"a"} (the allow_once).
    let rec = Recorder::new("agent-sess-PERM");
    rec.arm_permission(allow_reject_options()).await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-PERM");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    // Drain to Done; the permission round-trip happens during the turn.
    let done = loop {
        match tokio::time::timeout(Duration::from_secs(2), s.next())
            .await
            .expect("turn must complete (permission auto-approved)")
        {
            Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
            Some(_) => continue,
            None => panic!("stream ended without Done"),
        }
    };
    assert_eq!(done, "end_turn");

    // The agent recorded the client's reply: Selected the allow_once id "a".
    tokio::time::timeout(Duration::from_secs(2), rec.permission_replied.notified())
        .await
        .expect("client must have replied to the permission request");
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(Some("a".to_string())),
        "auto-approve selects the allow_once option"
    );
}

#[tokio::test]
async fn dead_safe_auto_policy_full_turn_no_deferral() {
    // DoD regression: even when a PermissionRegistry is attached and warm
    // turn metadata is available, the DEFAULT auto policy must stay on the
    // pre-slice immediate-decide path: no pending entry, no parking, and the
    // agent receives the same AllowOnce selection as before.
    let rec = Recorder::new("agent-sess-DSAFE");
    rec.arm_permission(allow_reject_options()).await;
    rec.gate_turn_on_permission.store(true, Ordering::SeqCst);
    rec.set_updates(vec![ScriptedUpdate::Text("after-perm")])
        .await;

    let registry = PermissionRegistry::new();
    let be = connect_recording(rec.clone())
        .await
        .with_permission_registry(Arc::clone(&registry));
    let key = bkey("bridge-DSAFE");
    let meta = turn_meta("ctx-dead-safe", 42, "op-dead-safe");
    let ctx = meta.context_id.clone();
    be.configure_turn(&key, meta).await;

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut s = be.prompt(&key, vec![]).await.unwrap();
        assert!(
            matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "after-perm"),
            "the gated post-permission chunk must arrive"
        );
        let done = loop {
            match s.next().await {
                Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
                Some(_) => continue,
                None => panic!("stream ended without Done"),
            }
        };
        assert_eq!(done, "end_turn");
    })
    .await
    .expect("default auto policy turn must complete without permission parking");

    tokio::time::timeout(Duration::from_secs(2), rec.permission_replied.notified())
        .await
        .expect("client must have replied to the permission request");
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(Some("a".to_string())),
        "auto policy must select the same AllowOnce option as the pre-slice path"
    );
    assert!(
        registry.pending(&ctx).is_empty(),
        "auto policy must not create a pending permission entry"
    );
}

#[tokio::test]
async fn permission_deny_selects_reject_or_cancelled() {
    // With a DENY policy injected via `with_policy`, the backend must reply
    // Selected{optionId:"r"} (the reject_once option) — not the allow.
    let rec = Recorder::new("agent-sess-DENY");
    rec.arm_permission(allow_reject_options()).await;
    let be = connect_recording(rec.clone())
        .await
        .with_policy(Arc::new(DenyPolicy));
    let key = bkey("bridge-DENY");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    let done = loop {
        match tokio::time::timeout(Duration::from_secs(2), s.next())
            .await
            .expect("turn must complete (permission denied)")
        {
            Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
            Some(_) => continue,
            None => panic!("stream ended without Done"),
        }
    };
    assert_eq!(done, "end_turn");

    tokio::time::timeout(Duration::from_secs(2), rec.permission_replied.notified())
        .await
        .expect("client must have replied to the permission request");
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(Some("r".to_string())),
        "deny selects the reject_once option"
    );
}

#[tokio::test]
async fn permission_deny_with_no_reject_option_is_cancelled() {
    // Deny policy, but the agent offers ONLY an allow_once option (no reject).
    // The conformant reply is then `Cancelled` (no reject to select, and we
    // must not approve under a deny).
    let rec = Recorder::new("agent-sess-DENYC");
    rec.arm_permission(vec![PermissionOption::new(
        PermissionOptionId::new("a"),
        "Allow once",
        PermissionOptionKind::AllowOnce,
    )])
    .await;
    let be = connect_recording(rec.clone())
        .await
        .with_policy(Arc::new(DenyPolicy));
    let key = bkey("bridge-DENYC");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    while tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("turn must complete")
        .is_some()
    {}

    tokio::time::timeout(Duration::from_secs(2), rec.permission_replied.notified())
        .await
        .expect("client must have replied");
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(None),
        "deny with no reject option → Cancelled"
    );
}

#[tokio::test]
async fn permission_approve_with_no_allow_option_is_cancelled() {
    // Bug #5 regression: Approve policy, but the agent offers ONLY a reject
    // option (no AllowOnce / AllowAlways). The old code fell back to
    // `req.options.first()` — selecting the RejectAlways — permanently
    // blacklisting the tool call under an approve policy (correctness
    // inversion). The fix: when no allow option exists, the backend must
    // reply `Cancelled` (does not grant, but does NOT permanently deny).
    let rec = Recorder::new("agent-sess-APPC");
    rec.arm_permission(vec![PermissionOption::new(
        PermissionOptionId::new("r"),
        "Reject always",
        PermissionOptionKind::RejectAlways,
    )])
    .await;
    // Default policy is auto-approve; no `with_policy` override needed.
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-APPC");

    let mut s = be.prompt(&key, vec![]).await.unwrap();
    while tokio::time::timeout(Duration::from_secs(2), s.next())
        .await
        .expect("turn must complete")
        .is_some()
    {}

    tokio::time::timeout(Duration::from_secs(2), rec.permission_replied.notified())
        .await
        .expect("client must have replied");
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(None),
        "approve with no allow option → Cancelled (never a reject option)"
    );
}

#[tokio::test]
async fn fs_read_request_is_unsupported() {
    // The backend registers NO `fs/read_text_file` handler and advertises no
    // fs caps, so the SDK's default dispatch auto-responds with a
    // method-not-found error to any inbound `fs/read_text_file`. We prove this
    // by having a fake AGENT issue `fs/read_text_file` BACK to the backend's
    // client and recording the reply: it must be `Err` (not a panic / hang),
    // and the connection must remain usable afterwards (a prompt completes).
    use agent_client_protocol::v1::schema::{ReadTextFileRequest, ReadTextFileResponse};

    // Agent records the outcome of its fs/read probe. Spawned BEFORE the client
    // connects so the initialize handshake succeeds.
    let err_flag = Arc::new(AtomicBool::new(false));
    let ok_flag = Arc::new(AtomicBool::new(false));
    let probe_done = Arc::new(Notify::new());
    // A second prompt round-trip after the probe proves the connection survives.
    let prompt_done = Arc::new(Notify::new());

    let (client_side, agent_side) = Channel::duplex();
    let err_f = Arc::clone(&err_flag);
    let ok_f = Arc::clone(&ok_flag);
    let probe_f = Arc::clone(&probe_done);
    let prompt_f = Arc::clone(&prompt_done);
    tokio::spawn(async move {
        let _ = Agent
            .v1()
            .name("fs-probe-agent")
            .on_receive_request(
                move |_req: InitializeRequest,
                      responder: agent_client_protocol::v1::Responder<InitializeResponse>,
                      _cx| async move {
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |_req: NewSessionRequest,
                      responder: agent_client_protocol::v1::Responder<NewSessionResponse>,
                      _cx| async move {
                    responder.respond(NewSessionResponse::new(AgentSessionId::new("fs-sess")))?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            // The prompt handler probes fs/read_text_file BACK at the client
            // mid-turn (offloaded), records the Err it gets, THEN ends the turn.
            // This mirrors the proven reverse-request mechanism and proves the
            // connection stays usable (the same turn completes).
            .on_receive_request(
                move |_req: PromptRequest,
                      responder: agent_client_protocol::v1::Responder<PromptResponse>,
                      cx: ConnectionTo<Client>| {
                    let err_f = Arc::clone(&err_f);
                    let ok_f = Arc::clone(&ok_f);
                    let probe_f = Arc::clone(&probe_f);
                    let prompt_f = Arc::clone(&prompt_f);
                    async move {
                        let cx2 = cx.clone();
                        cx.spawn(async move {
                            let req = ReadTextFileRequest::new(
                                AgentSessionId::new("fs-sess"),
                                "/etc/hosts",
                            );
                            let res: Result<ReadTextFileResponse, _> =
                                cx2.send_request(req).block_task().await;
                            match res {
                                Ok(_) => ok_f.store(true, Ordering::SeqCst),
                                Err(_) => err_f.store(true, Ordering::SeqCst),
                            }
                            probe_f.notify_one();
                            // Connection still usable: end the turn normally.
                            responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                            prompt_f.notify_one();
                            Ok(())
                        })?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(agent_side)
            .await;
    });

    let be = AcpBackend::connect(client_side, test_config())
        .await
        .expect("client initialize");

    // Drive a prompt; the agent's prompt handler issues the fs/read probe.
    let key = bkey("bridge-FS");
    let mut s = be.prompt(&key, vec![]).await.unwrap();

    // The agent's fs/read_text_file probe must return Err (unsupported), promptly.
    tokio::time::timeout(Duration::from_secs(3), probe_done.notified())
        .await
        .expect("fs/read probe must complete (not hang)");
    assert!(
        err_flag.load(Ordering::SeqCst),
        "fs/read_text_file must be unsupported (method-not-found Err)"
    );
    assert!(
        !ok_flag.load(Ordering::SeqCst),
        "fs/read_text_file must NOT succeed (no fs caps advertised)"
    );

    // The connection is still usable: the same turn completes (Done).
    let completed = loop {
        match tokio::time::timeout(Duration::from_secs(2), s.next())
            .await
            .expect("connection still usable after unsupported request")
        {
            Some(Ok(Update::Done { .. })) => break true,
            Some(_) => continue,
            None => break false,
        }
    };
    assert!(
        completed,
        "the connection keeps working after an unsupported request"
    );
    // The agent saw the post-probe prompt too.
    tokio::time::timeout(Duration::from_secs(2), prompt_done.notified())
        .await
        .expect("post-probe prompt must reach the agent");
}

#[tokio::test]
async fn permission_mid_prompt_does_not_stall_loop() {
    // [Cx-M4] THE KEY TEST. The agent, mid-turn, issues a
    // `session/request_permission` request and WAITS for the client's reply
    // BEFORE emitting its remaining `agent_message_chunk`(s) + the
    // `PromptResponse` (`gate_turn_on_permission`). The backend's permission
    // handler runs ON the client's dispatch loop; if it BLOCKED the loop while
    // deciding/responding, the reply could never be sent → the gated chunks
    // and the prompt result could never arrive → this test would HANG. The
    // outer `timeout` makes such a regression FAIL FAST.
    let rec = Recorder::new("agent-sess-MID");
    rec.arm_permission(allow_reject_options()).await;
    rec.gate_turn_on_permission.store(true, Ordering::SeqCst);
    rec.set_updates(vec![ScriptedUpdate::Text("after-perm")])
        .await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-MID");

    let driven = tokio::time::timeout(Duration::from_secs(5), async {
        let mut s = be.prompt(&key, vec![]).await.unwrap();
        // The chunk is emitted ONLY after the permission reply was received by
        // the agent — so receiving it proves the reply round-tripped, i.e. the
        // client's permission handler did NOT stall the loop.
        assert!(
            matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "after-perm"),
            "the post-permission chunk must arrive (loop not stalled)"
        );
        let done = loop {
            match s.next().await {
                Some(Ok(Update::Done { stop_reason, .. })) => break stop_reason,
                Some(_) => continue,
                None => panic!("stream ended without Done"),
            }
        };
        assert_eq!(done, "end_turn");
    })
    .await;
    driven.expect("mid-prompt permission must not stall the loop (stream completes)");

    // And the backend's auto-approve selected the allow_once "a".
    assert_eq!(
        *rec.permission_reply.lock().await,
        Some(Some("a".to_string())),
        "auto-approve selected allow_once mid-prompt"
    );
}

// ── Task 6: set_mode / model config / authenticate ─────────────────────────

/// `test_config` with a configured `mode`.
fn test_config_with_mode(mode: &str) -> AcpConfig {
    AcpConfig {
        mode: Some(mode.to_string()),
        ..test_config()
    }
}

#[tokio::test]
async fn set_mode_applied_after_session_new() {
    // With a configured mode, minting a session sends ONE `session/set_mode`
    // carrying that mode id; a second `ensure_session` (same key) reuses the
    // session and does NOT re-apply it (once per session, tied to the mint).
    let rec = Recorder::new("agent-sess-MODE");
    let be = connect_recording_with(rec.clone(), test_config_with_mode("yolo")).await;
    let key = bkey("bridge-MODE");

    be.ensure_session(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.set_mode_seen.notified())
        .await
        .expect("set_mode must reach the agent after session/new");
    assert_eq!(
        rec.set_modes.lock().await.as_slice(),
        &["yolo"],
        "set_mode applied once with the configured mode id"
    );

    // Reuse: a second ensure_session must NOT re-apply set_mode.
    be.ensure_session(&key).await.unwrap();
    assert_eq!(
        rec.set_modes.lock().await.as_slice(),
        &["yolo"],
        "set_mode is applied exactly once per session (not per prompt/ensure)"
    );
}

#[tokio::test]
async fn set_mode_bad_id_is_hard_error_and_leaves_cell_uninitialized() {
    // The agent REJECTS the configured mode id. Because set_mode is configured
    // INSIDE the shielded init task (before the id is published), a hard
    // `?`-error makes initialization FAIL and the `OnceCell` stays
    // UNINITIALIZED. So:
    //   (a) `ensure_session` returns the hard error, AND
    //   (b) a SECOND `ensure_session` re-runs the FULL mint+set_mode (re-mints,
    //       re-attempts set_mode) and also errors — it does NOT silently
    //       proceed on a committed-but-unconfigured session in the WRONG mode.
    let rec = Recorder::new("agent-sess-BADMODE");
    rec.reject_set_mode.store(true, Ordering::SeqCst);
    let be = connect_recording_with(rec.clone(), test_config_with_mode("nonexistent")).await;
    let key = bkey("bridge-BADMODE");

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            assert_eq!(diagnostic.code().as_str(), "acp.config.mode_rejected");
        }
        other => panic!("a rejected set_mode must fail session setup, got {other:?}"),
    }
    // The agent recorded the (rejected) mode request from the first attempt.
    assert_eq!(rec.set_modes.lock().await.as_slice(), &["nonexistent"]);
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "first ensure_session minted exactly once"
    );

    // SECOND attempt: cell is uninitialized → the closure re-runs → re-mints
    // and re-attempts set_mode, then errors again. NOT a silent success.
    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            assert_eq!(diagnostic.code().as_str(), "acp.config.mode_rejected");
        }
        other => panic!(
            "a re-attempt after a set_mode failure must re-run and error, \
                 not silently proceed unconfigured, got {other:?}"
        ),
    }
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        2,
        "the uninitialized cell makes the SECOND ensure_session re-mint (no masking)"
    );
    assert_eq!(
        rec.set_modes.lock().await.as_slice(),
        &["nonexistent", "nonexistent"],
        "set_mode is re-attempted on retry (committed-but-unconfigured session is impossible)"
    );
}

#[tokio::test]
async fn non_advertised_model_fails_mint() {
    let rec = Recorder::new("agent-sess-MODELERR");
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        model: Some("missing-model".to_string()),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-MODELERR");

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            let cause = diagnostic.causes().join(" ");
            assert!(cause.contains("agent recorder"), "{cause}");
            assert!(cause.contains("missing-model"), "{cause}");
            assert!(cause.contains("valid models:"), "{cause}");
            assert!(cause.contains("gpt-x"), "{cause}");
        }
        other => panic!("non-advertised model must fail mint, got {other:?}"),
    }
    assert!(
        rec.set_config_options.lock().await.is_empty(),
        "invalid model must fail before set_config_option is sent"
    );
}

#[tokio::test]
async fn models_field_folds_model_and_effort_into_set_model() {
    let rec = Recorder::new("agent-sess-MODELS-FOLD");
    rec.advertise_session_models(
        "gpt-5.6-sol[medium]",
        &[
            "gpt-5.6-sol[medium]",
            "gpt-5.6-sol[high]",
            "gpt-5.6-sol[xhigh]",
        ],
    )
    .await;
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-MODELS-FOLD");
    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some(Effort::Xhigh),
            mode: None,
        }),
    )
    .await
    .unwrap();

    be.ensure_session(&key).await.unwrap();

    assert_eq!(
        rec.set_models.lock().await.as_slice(),
        &["gpt-5.6-sol[xhigh]".to_string()],
        "effort-suffixed model surfaces must select the exact modelId via session/set_model"
    );
    assert!(
        rec.set_config_options.lock().await.is_empty(),
        "models field takes precedence over legacy model/effort config options"
    );
    let catalog = be.session_catalog(&key).expect("catalog retained");
    assert_eq!(catalog.current_model.as_deref(), Some("gpt-5.6-sol[xhigh]"));
    assert_eq!(
        catalog.models,
        vec![
            "gpt-5.6-sol[medium]",
            "gpt-5.6-sol[high]",
            "gpt-5.6-sol[xhigh]"
        ]
    );
}

#[tokio::test]
async fn models_field_set_model_rejection_maps_informative_error() {
    let rec = Recorder::new("agent-sess-MODELS-REJECT");
    rec.advertise_session_models(
        "gpt-5.6-sol[medium]",
        &[
            "gpt-5.6-sol[medium]",
            "gpt-5.6-sol[high]",
            "gpt-5.6-sol[xhigh]",
        ],
    )
    .await;
    rec.reject_set_model.store(true, Ordering::SeqCst);
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-MODELS-REJECT");
    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some(Effort::Xhigh),
            mode: None,
        }),
    )
    .await
    .unwrap();

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            assert_eq!(diagnostic.code().as_str(), "acp.config.model_rejected");
            let cause = diagnostic.causes().join(" ");
            assert!(
                cause.contains("session/set_model rejected modelId=gpt-5.6-sol[xhigh]"),
                "{cause}"
            );
            assert!(cause.contains("unknown model id"), "{cause}");
        }
        other => panic!("a rejected set_model must fail session setup, got {other:?}"),
    }
    assert_eq!(
        rec.set_models.lock().await.as_slice(),
        &["gpt-5.6-sol[xhigh]".to_string()]
    );
    assert!(rec.set_config_options.lock().await.is_empty());
}

#[tokio::test]
async fn models_field_effort_only_uses_current_model_base_at_mint() {
    let rec = Recorder::new("agent-sess-MODELS-EFFORT-ONLY");
    rec.advertise_session_models(
        "gpt-5.6-sol[medium]",
        &[
            "gpt-5.6-sol[medium]",
            "gpt-5.6-sol[high]",
            "gpt-5.6-sol[xhigh]",
        ],
    )
    .await;
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-MODELS-EFFORT-ONLY");
    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::Xhigh),
            mode: None,
        }),
    )
    .await
    .unwrap();

    be.ensure_session(&key).await.unwrap();

    assert_eq!(
        rec.set_models.lock().await.as_slice(),
        &["gpt-5.6-sol[xhigh]".to_string()],
        "effort-only models-field selection must use the current model base"
    );
    assert!(
        rec.set_config_options.lock().await.is_empty(),
        "models field effort selection must not fall through to config options"
    );
    let catalog = be.session_catalog(&key).expect("catalog retained");
    assert_eq!(catalog.current_model.as_deref(), Some("gpt-5.6-sol[xhigh]"));
}

#[tokio::test]
async fn mixed_models_field_effort_only_nonmatching_base_warn_skips_at_mint() {
    let rec = Recorder::new("agent-sess-MODELS-EFFORT-DROP");
    rec.advertise_session_models(
        "haiku",
        &["haiku", "gpt-5.6-sol[medium]", "gpt-5.6-sol[xhigh]"],
    )
    .await;
    rec.advertise_effort_config.store(false, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-MODELS-EFFORT-DROP");
    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::Xhigh),
            mode: None,
        }),
    )
    .await
    .unwrap();

    be.ensure_session(&key)
        .await
        .expect("mint keeps legacy best-effort semantics after warning");

    assert!(rec.set_models.lock().await.is_empty());
    assert!(rec.set_config_options.lock().await.is_empty());
    let catalog = be.session_catalog(&key).expect("catalog retained");
    assert_eq!(catalog.current_model.as_deref(), Some("haiku"));
}

#[tokio::test]
async fn legacy_config_option_model_path_still_applies_when_models_absent() {
    let rec = Recorder::new("agent-sess-LEGACY-MODEL");
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        model: Some("m".to_string()),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-LEGACY-MODEL");

    be.ensure_session(&key).await.unwrap();

    assert!(rec.set_models.lock().await.is_empty());
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("model".to_string(), "m".to_string())],
        "agents without models state keep the legacy config-option path"
    );
}

#[tokio::test]
async fn models_field_unadvertised_model_fails_before_rpc_with_catalog() {
    let rec = Recorder::new("agent-sess-MODELS-MISS");
    rec.advertise_model_config.store(false, Ordering::SeqCst);
    rec.advertise_effort_config.store(false, Ordering::SeqCst);
    rec.advertise_session_models("gpt-5.5[medium]", &["gpt-5.5[medium]", "gpt-5.5[xhigh]"])
        .await;
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-MODELS-MISS");
    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some(Effort::Xhigh),
            mode: None,
        }),
    )
    .await
    .unwrap();

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            let cause = diagnostic.causes().join(" ");
            assert!(cause.contains("gpt-5.6-sol with effort xhigh"), "{cause}");
            assert!(cause.contains("valid models:"), "{cause}");
            assert!(cause.contains("gpt-5.5[medium]"), "{cause}");
            assert!(cause.contains("gpt-5.5[xhigh]"), "{cause}");
        }
        other => panic!("unadvertised models-field selection must fail mint, got {other:?}"),
    }
    assert!(
        rec.set_models.lock().await.is_empty() && rec.set_config_options.lock().await.is_empty(),
        "invalid model/effort must fail before any model-selection RPC"
    );
}

#[tokio::test]
async fn describe_options_reads_models_field_over_config_option_models() {
    let rec = Recorder::new("agent-sess-MODELS-DESCRIBE");
    rec.advertise_session_models(
        "gpt-5.6-sol[medium]",
        &["gpt-5.6-sol[medium]", "gpt-5.6-sol[xhigh]"],
    )
    .await;
    let be = connect_recording(rec.clone()).await;

    let caps = be
        .describe_options(std::path::Path::new("/tmp"))
        .await
        .expect("describe_options succeeds");

    assert_eq!(caps.current_model.as_deref(), Some("gpt-5.6-sol[medium]"));
    assert_eq!(
        caps.models,
        vec!["gpt-5.6-sol[medium]", "gpt-5.6-sol[xhigh]"]
    );
    assert!(caps.model_configurable);
    assert_eq!(
        caps.effort_levels,
        vec!["low", "medium", "high", "xhigh", "max"],
        "legacy config options still contribute separate effort capabilities"
    );
}

#[tokio::test]
async fn authenticate_failure_surfaces_agent_not_authenticated() {
    // The agent advertises an auth method, then REJECTS `authenticate`. The
    // backend must surface a structured authentication failure from `connect` (hard fail).
    let rec = Recorder::new("agent-sess-AUTH");
    rec.advertise_auth_method("oauth").await;
    rec.reject_authenticate.store(true, Ordering::SeqCst);

    let (client_side, agent_side) = Channel::duplex();
    spawn_recording_agent(agent_side, rec.clone());
    match AcpBackend::connect(client_side, test_config()).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::Authenticate,
                DiagnosticFailureClass::Authentication,
                false,
            );
            assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
        }
        Ok(_) => panic!("authenticate failure must fail connect"),
    }
    // The backend attempted authenticate with the advertised method id.
    assert_eq!(rec.authenticates.lock().await.as_slice(), &["oauth"]);
}

#[tokio::test]
async fn authenticate_attempts_first_advertised_method() {
    // An agent that advertises a method and ACCEPTS `authenticate` connects
    // cleanly; the backend used the first advertised method id.
    let rec = Recorder::new("agent-sess-AUTHOK");
    rec.advertise_auth_method("oauth").await;
    let be = connect_recording(rec.clone()).await;
    // Connected successfully -> authenticate was attempted with "oauth".
    assert_eq!(rec.authenticates.lock().await.as_slice(), &["oauth"]);
    // And the backend captured the advertised method.
    assert_eq!(be.auth_methods().map(<[_]>::len), Some(1));
}

#[tokio::test]
async fn pre_authenticated_skips_advertised_auth_method() {
    let rec = Recorder::new("agent-sess-PREAUTH");
    rec.advertise_auth_method("chat-gpt").await;
    let cfg = AcpConfig {
        pre_authenticated: true,
        ..test_config()
    };

    let _be = connect_recording_with(rec.clone(), cfg).await;

    assert!(
        rec.authenticates.lock().await.is_empty(),
        "ambient credentials must not trigger an interactive authenticate request"
    );
}

#[tokio::test]
async fn pre_authenticated_rejects_explicit_auth_method() {
    let (client_side, _agent_side) = Channel::duplex();
    let cfg = AcpConfig {
        auth_method: Some("chat-gpt".to_string()),
        pre_authenticated: true,
        ..test_config()
    };

    match AcpBackend::connect(client_side, cfg).await {
        Err(BridgeError::ConfigInvalid { reason }) => {
            assert!(reason.contains("pre_authenticated"), "{reason}");
            assert!(reason.contains("auth_method"), "{reason}");
        }
        Err(other) => panic!("expected ConfigInvalid, got {other:?}"),
        Ok(_) => panic!("contradictory auth policy must not connect"),
    }
}

fn auth_method(id: &'static str) -> AuthMethod {
    AuthMethod::Agent(AuthMethodAgent::new(AuthMethodId::new(id), id))
}

#[test]
fn choose_auth_method_prefers_chatgpt_over_api_key_default() {
    let advertised = vec![auth_method("api-key"), auth_method("chat-gpt")];
    let chosen = AcpBackend::choose_auth_method(None, &advertised).expect("auth method selected");

    assert_eq!(chosen.0.as_ref(), "chat-gpt");
}

#[test]
fn choose_auth_method_prefers_new_chatgpt_id_over_legacy_order() {
    let advertised = vec![
        auth_method("chatgpt"),
        auth_method("chat-gpt"),
        auth_method("api-key"),
    ];
    let chosen = AcpBackend::choose_auth_method(None, &advertised).expect("auth method selected");

    assert_eq!(chosen.0.as_ref(), "chat-gpt");
}

#[test]
fn choose_auth_method_falls_back_to_first_without_chatgpt() {
    let advertised = vec![auth_method("api-key"), auth_method("oauth")];
    let chosen = AcpBackend::choose_auth_method(None, &advertised).expect("auth method selected");

    assert_eq!(chosen.0.as_ref(), "api-key");
}

#[test]
fn choose_auth_method_supports_legacy_chatgpt_id() {
    let advertised = vec![auth_method("codex-api-key"), auth_method("chatgpt")];
    let chosen = AcpBackend::choose_auth_method(None, &advertised).expect("auth method selected");

    assert_eq!(chosen.0.as_ref(), "chatgpt");
}

#[test]
fn choose_auth_method_configured_value_wins() {
    let advertised = vec![auth_method("api-key"), auth_method("chat-gpt")];
    let chosen =
        AcpBackend::choose_auth_method(Some("custom"), &advertised).expect("auth method selected");

    assert_eq!(chosen.0.as_ref(), "custom");
}

#[test]
fn choose_auth_method_none_skips_even_when_advertised() {
    // `auth_method = "none"` is the operator opt-out for agents that are
    // already authenticated out-of-band (e.g. codex with a valid
    // ~/.codex/auth.json): skip client-driven `authenticate` even though the
    // agent advertises methods — codex-acp's `chat-gpt` flow otherwise falls
    // into an interactive browser OAuth and hangs headless runs.
    let advertised = vec![auth_method("api-key"), auth_method("chat-gpt")];
    assert!(AcpBackend::choose_auth_method(Some("none"), &advertised).is_none());
}

#[tokio::test]
async fn no_auth_methods_skips_authenticate() {
    // An agent that advertises NO auth methods needs no client-driven auth:
    // the backend must SKIP `authenticate` entirely (no request on the wire).
    let rec = Recorder::new("agent-sess-NOAUTH");
    // (default: auth_methods empty)
    let _be = connect_recording(rec.clone()).await;
    assert!(
        rec.authenticates.lock().await.is_empty(),
        "no advertised auth methods -> authenticate must be skipped"
    );
}

#[tokio::test]
async fn handshake_timeout_surfaces_clear_error() {
    // A non-responsive agent that opens stdio but NEVER answers `initialize`
    // must surface a clear BOUNDED error within `handshake_timeout`, not hang.
    let (client_side, agent_side) = Channel::duplex();
    spawn_hung_agent(agent_side);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        AcpBackend::connect(client_side, test_config_short_handshake()),
    )
    .await
    .expect("connect must return within the handshake bound, not hang");
    match outcome {
        Err(error) => {
            assert_agent_failure(
                &error,
                DiagnosticPhase::Initialize,
                DiagnosticFailureClass::Timeout,
                false,
            );
        }
        Ok(_) => panic!("a hung initialize handshake must surface a clear error, got Ok"),
    }
}

/// Spawn a fake agent that ANSWERS `initialize` (advertising one auth method)
/// but NEVER answers `authenticate` — it parks the responder forever. Models an
/// agent that hangs on the auth step; `authenticate` must be bounded by the
/// same `handshake_timeout` as `initialize` (B3) or `connect` would hang.
fn spawn_init_ok_auth_hangs_agent(channel: Channel) {
    tokio::spawn(async move {
        let _ = Agent
            .v1()
            .name("auth-hang-agent")
            .on_receive_request(
                move |_req: InitializeRequest,
                      responder: agent_client_protocol::v1::Responder<InitializeResponse>,
                      _cx| async move {
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1).auth_methods(vec![
                            AuthMethod::Agent(AuthMethodAgent::new(
                                AuthMethodId::new("oauth"),
                                "OAuth",
                            )),
                        ]),
                    )?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                move |_req: agent_client_protocol::v1::schema::AuthenticateRequest,
                      responder: agent_client_protocol::v1::Responder<
                    agent_client_protocol::v1::schema::AuthenticateResponse,
                >,
                      _cx| async move {
                    let _held = responder;
                    // Never respond: park forever holding the responder so the
                    // client's `authenticate` request hangs (channel stays open).
                    std::future::pending::<()>().await;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(channel)
            .await;
    });
}

#[tokio::test]
async fn authenticate_hang_is_bounded() {
    // B3: an agent that answers `initialize` but HANGS on `authenticate` must
    // NOT block `connect` forever — `authenticate` is inside the bounded
    // handshake, so `connect` returns a clear error within `handshake_timeout`.
    // Outer timeout so a regression (unbounded authenticate) fails FAST.
    let (client_side, agent_side) = Channel::duplex();
    spawn_init_ok_auth_hangs_agent(agent_side);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        AcpBackend::connect(client_side, test_config_short_handshake()),
    )
    .await
    .expect("connect must return within the handshake bound, not hang on authenticate");
    match outcome {
        Err(error) => {
            assert_agent_failure(
                &error,
                DiagnosticPhase::Authenticate,
                DiagnosticFailureClass::Timeout,
                false,
            );
        }
        Ok(_) => panic!("a hung authenticate must surface a clear bounded error, got Ok"),
    }
}

#[tokio::test]
async fn configured_auth_method_not_advertised_still_attempts() {
    // I4: a configured `auth_method` that the agent did NOT advertise is still
    // attempted (the agent is authoritative). Here the agent advertises a
    // DIFFERENT method ("oauth") and REJECTS the (mismatched) configured one;
    // the backend attempts the configured id, warns about the mismatch, and the
    // rejection surfaces cleanly as a structured authentication failure.
    let rec = Recorder::new("agent-sess-AUTHMISMATCH");
    rec.advertise_auth_method("oauth").await;
    rec.reject_authenticate.store(true, Ordering::SeqCst);
    let cfg = AcpConfig {
        auth_method: Some("apikey".to_string()),
        ..test_config()
    };
    let (client_side, agent_side) = Channel::duplex();
    spawn_recording_agent(agent_side, rec.clone());
    match AcpBackend::connect(client_side, cfg).await {
        Err(error) => {
            assert_agent_failure(
                &error,
                DiagnosticPhase::Authenticate,
                DiagnosticFailureClass::Authentication,
                false,
            );
        }
        Ok(_) => panic!("a mismatched+rejected auth_method must fail cleanly"),
    }
    // The backend attempted the CONFIGURED method id (not the advertised one).
    assert_eq!(rec.authenticates.lock().await.as_slice(), &["apikey"]);
}

// ── Task 6 (Increment 3b): per-session config stash ───────────────────────

#[tokio::test]
async fn configure_session_applies_model_mode_at_mint() {
    // `configure_session(S, cfg)` STASHES the per-session config; `ensure_session`
    // (driven here directly, exactly as `prompt` does) reads the stash for S at
    // mint and applies BOTH `session/set_mode(mode)` (hard) and
    // `session/set_config_option(model)` for S's agent session — with NO
    // model/mode baked into `AcpConfig` (proving the stash, not the static config,
    // is what drove the configuration).
    let rec = Recorder::new("agent-sess-CFG");
    let be = connect_recording(rec.clone()).await; // test_config(): no model/mode
    let key = bkey("bridge-CFG");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("m".to_string()),
            effort: None,
            mode: Some("x".to_string()),
        }),
    )
    .await
    .unwrap();

    be.ensure_session(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.set_mode_seen.notified())
        .await
        .expect("set_mode must reach the agent after session/new");
    tokio::time::timeout(Duration::from_secs(2), rec.set_config_seen.notified())
        .await
        .expect("set_config_option(model) must reach the agent after session/new");
    assert_eq!(
        rec.set_modes.lock().await.as_slice(),
        &["x"],
        "stashed mode applied at mint"
    );
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("model".to_string(), "m".to_string())],
        "stashed model applied at mint"
    );
}

#[tokio::test]
async fn same_session_catalog_preserves_configured_surface_until_release() {
    let rec = Recorder::new("agent-sess-CATALOG");
    *rec.session_modes.lock().await = Some(SessionModeState::new(
        "default",
        vec![
            SessionMode::new("default", "Default"),
            SessionMode::new("x", "X"),
            SessionMode::new("plan", "Plan"),
        ],
    ));
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CATALOG");
    backend
        .configure_session(
            &session,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("m".to_string()),
                effort: Some(Effort::High),
                mode: Some("x".to_string()),
            }),
        )
        .await
        .unwrap();

    let mut stream = backend.prompt(&session, Vec::new()).await.unwrap();
    while let Some(update) = stream.next().await {
        if matches!(update.unwrap(), Update::Done { .. }) {
            break;
        }
    }

    let catalog = backend
        .session_catalog(&session)
        .expect("the exact live session retains its catalog");
    assert_eq!(catalog.current_model.as_deref(), Some("m"));
    assert_eq!(
        catalog.models,
        vec!["default", "m", "a", "b", "gpt-x", "haiku"]
    );
    assert_eq!(
        catalog.effort_levels,
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(catalog.current_mode.as_deref(), Some("x"));
    assert_eq!(catalog.modes, vec!["default", "x", "plan"]);
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert_eq!(rec.prompt_log.lock().await.as_slice(), &["start", "end"]);

    backend.release_session_checked(&session).await.unwrap();
    assert_eq!(backend.session_catalog(&session), None);
}

#[tokio::test]
async fn alias_model_resolution_reports_resolved_raw_model_in_session_catalog() {
    let rec = Recorder::new("agent-sess-ALIAS-CATALOG");
    *rec.model_config_current.lock().await = "m".to_string();
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-ALIAS-CATALOG");
    backend
        .configure_session(
            &session,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("opus".to_string()),
                effort: None,
                mode: None,
            }),
        )
        .await
        .unwrap();

    let mut stream = backend.prompt(&session, Vec::new()).await.unwrap();
    while let Some(update) = stream.next().await {
        if matches!(update.unwrap(), Update::Done { .. }) {
            break;
        }
    }

    let catalog = backend
        .session_catalog(&session)
        .expect("session catalog populated after alias apply");
    assert_eq!(
        catalog.current_model.as_deref(),
        Some("default"),
        "alias 'opus' must report the adapter-confirmed raw model ID 'default'"
    );
}

#[tokio::test]
async fn unconfirmed_model_option_clears_session_catalog_current_model() {
    let rec = Recorder::new("agent-sess-UNCONFIRMED");
    *rec.model_config_current.lock().await = "default".to_string();
    rec.empty_config_response_on_set
        .store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-UNCONFIRMED");
    backend
        .configure_session(
            &session,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("m".to_string()),
                effort: Some(Effort::High),
                mode: None,
            }),
        )
        .await
        .unwrap();

    let mut stream = backend.prompt(&session, Vec::new()).await.unwrap();
    while let Some(update) = stream.next().await {
        if matches!(update.unwrap(), Update::Done { .. }) {
            break;
        }
    }

    let catalog = backend
        .session_catalog(&session)
        .expect("session catalog retained even when model confirmation was empty");
    assert_eq!(
            catalog.current_model, None,
            "empty refreshed config_options must clear current_model rather than report stale pre-change model"
        );
}

#[tokio::test]
async fn effort_refresh_restores_model_confirmation_after_empty_model_response() {
    let rec = Recorder::new("agent-sess-RECONFIRMED");
    *rec.model_config_current.lock().await = "default".to_string();
    // Model set_config_option returns empty options (unconfirmed), then effort
    // set_config_option returns a fresh full option list reporting current model "m".
    rec.empty_config_response_on_set
        .store(true, Ordering::SeqCst);
    let flip = Arc::clone(&rec.empty_config_response_on_set);
    let seen = Arc::clone(&rec.set_config_seen);
    let flipper = tokio::spawn(async move {
        // Wait for the first set_config_option (model), then re-enable refreshed options
        // before the second set_config_option (effort) runs.
        seen.notified().await;
        flip.store(false, Ordering::SeqCst);
    });
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-RECONFIRMED");
    backend
        .configure_session(
            &session,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("m".to_string()),
                effort: Some(Effort::High),
                mode: None,
            }),
        )
        .await
        .unwrap();

    let mut stream = backend.prompt(&session, Vec::new()).await.unwrap();
    while let Some(update) = stream.next().await {
        if matches!(update.unwrap(), Update::Done { .. }) {
            break;
        }
    }
    flipper.await.unwrap();

    let catalog = backend
        .session_catalog(&session)
        .expect("session catalog retained");
    assert_eq!(
        catalog.current_model.as_deref(),
        Some("m"),
        "subsequent non-empty effort refresh reporting current model must restore confirmation"
    );
}

#[tokio::test]
async fn describe_options_reads_advertised_config_options() {
    // The default recording agent advertises a model select + an effort select at session/new.
    // describe_options reads them into AgentCaps WITHOUT sending a prompt or configuring anything.
    let rec = Recorder::new("agent-sess-DESCRIBE");
    let be = connect_recording(rec.clone()).await;
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let caps = be
        .describe_options_observed(std::path::Path::new("/tmp"), observer.clone())
        .await
        .expect("describe_options succeeds");
    assert_eq!(caps.current_model.as_deref(), Some("default"));
    assert_eq!(
        caps.models,
        vec!["default", "m", "a", "b", "gpt-x", "haiku"]
    );
    assert_eq!(
        caps.effort_levels,
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    assert!(caps.modes.is_empty(), "no mode select advertised");
    // Exactly one throwaway session/new, no prompt, no model/mode configuration.
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert!(rec.prompt_log.lock().await.is_empty(), "no prompt sent");
    assert!(
        rec.set_config_options.lock().await.is_empty() && rec.set_modes.lock().await.is_empty(),
        "describe_options configures nothing"
    );
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .all(|event| event.transition().phase() == DiagnosticPhase::SessionCreate));
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
}

#[tokio::test]
async fn describe_options_observed_reports_structured_session_failure() {
    let (client_side, agent_side) = Channel::duplex();
    spawn_session_rejecting_agent(agent_side, "discovery session rejected");
    let backend = AcpBackend::connect(client_side, test_config())
        .await
        .unwrap();
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

    let error = backend
        .describe_options_observed(std::path::Path::new("/tmp"), observer.clone())
        .await
        .expect_err("rejected discovery session must fail");

    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::SessionCreate,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert_eq!(
        diagnostic.disposition(),
        FailureDisposition::RetrySameTarget
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.discovery.session_create.transport"
    );
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
}

#[tokio::test]
async fn describe_options_observer_failure_prevents_session_creation() {
    let rec = Recorder::new("agent-sess-DESCRIBE-OBSERVER-FAIL");
    let backend = connect_recording(rec.clone()).await;
    let observer = Arc::new(RejectOnRecord {
        count: AtomicU64::new(0),
        reject_at: 1,
    });

    let error = backend
        .describe_options_observed(std::path::Path::new("/tmp"), observer)
        .await
        .expect_err("failed started-event write must stop discovery");

    assert!(matches!(error, BridgeError::StoreFailure));
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn describe_options_reads_session_mode_state() {
    let rec = Recorder::new("agent-sess-DESCRIBE-MODES");
    rec.advertise_model_config.store(false, Ordering::SeqCst);
    rec.advertise_effort_config.store(false, Ordering::SeqCst);
    *rec.session_modes.lock().await = Some(SessionModeState::new(
        "acceptEdits",
        vec![
            SessionMode::new("default", "Default"),
            SessionMode::new("acceptEdits", "Accept edits"),
            SessionMode::new("plan", "Plan"),
        ],
    ));
    let be = connect_recording(rec.clone()).await;

    let caps = be
        .describe_options(std::path::Path::new("/tmp"))
        .await
        .expect("describe_options succeeds");

    assert_eq!(caps.current_mode.as_deref(), Some("acceptEdits"));
    assert_eq!(caps.modes, vec!["default", "acceptEdits", "plan"]);
    assert!(caps.models.is_empty());
    assert!(caps.effort_levels.is_empty());
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert!(rec.prompt_log.lock().await.is_empty(), "no prompt sent");
    assert!(
        rec.set_config_options.lock().await.is_empty() && rec.set_modes.lock().await.is_empty(),
        "describe_options configures nothing"
    );
}

#[tokio::test]
async fn per_session_config_is_isolated() {
    // ONE backend, TWO bridge sessions, each configured with a DIFFERENT model.
    // Minting each reads ITS OWN stash entry: the agent must see model="a"
    // for S1 and model="b" for S2 — no bleed across sessions on the shared
    // connection. (The fake mints the same agent id for both, which is fine: the
    // stash is keyed by the BRIDGE SessionId, so the values stay separate.)
    let rec = Recorder::new("agent-sess-ISO");
    let be = connect_recording(rec.clone()).await;
    let s1 = bkey("bridge-ISO-1");
    let s2 = bkey("bridge-ISO-2");

    be.configure_session(
        &s1,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("a".to_string()),
            effort: None,
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.configure_session(
        &s2,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("b".to_string()),
            effort: None,
            mode: None,
        }),
    )
    .await
    .unwrap();

    be.ensure_session(&s1).await.unwrap();
    be.ensure_session(&s2).await.unwrap();
    // Two mints → two model config calls. `ensure_session` only returns AFTER its
    // mint closure (which sends + awaits set_config_option) runs,
    // so both calls have completed their config update by here; assert on the
    // recorded vec rather than the (single-permit) `Notify` to avoid coalescing.
    let mut models = rec
        .set_config_options
        .lock()
        .await
        .iter()
        .filter(|(id, _)| id == "model")
        .map(|(_, value)| value.clone())
        .collect::<Vec<_>>();
    models.sort();
    assert_eq!(
        models.as_slice(),
        &["a", "b"],
        "each session applied its OWN stashed model — no bleed across sessions"
    );
}

#[tokio::test]
async fn two_nodes_one_generation_signal_once_and_share_result_host_signal_semantics() {
    let process = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");
    let observed = process.clone();
    let first = ResourceFlightOwnerV1::new(NodeId::parse("node-a").unwrap(), "session-a").unwrap();
    let second = ResourceFlightOwnerV1::new(NodeId::parse("node-b").unwrap(), "session-b").unwrap();
    process.attach_owner(first.clone()).unwrap();
    process.attach_owner(second.clone()).unwrap();

    let supervised = Arc::new(StdMutex::new(Some(process)));
    let container = None;
    let reaped = Arc::new(AtomicBool::new(false));
    let dispatch_gate = Arc::new(StdMutex::new(()));
    let unavailable = Arc::new(AtomicBool::new(false));
    let left = AcpBackend::escalate_terminate(
        &supervised,
        &container,
        &reaped,
        &dispatch_gate,
        &unavailable,
    );
    let right = AcpBackend::escalate_terminate(
        &supervised,
        &container,
        &reaped,
        &dispatch_gate,
        &unavailable,
    );
    tokio::join!(left, right);

    assert!(unavailable.load(Ordering::SeqCst));
    assert!(matches!(
        observed.flight_state().unwrap(),
        bridge_core::resource_flight::ResourceFlightStateV1::Settled { .. }
    ));
    let rows = observed.journal_records().unwrap();
    assert_eq!(
            rows.iter()
                .filter(|row| matches!(
                    row.event,
                    bridge_core::retained_resource_flight::ResourceFlightJournalEventV1::ProcessSignalsObserved {
                        ..
                    }
                ))
                .count(),
            1,
            "both ACP escalations must join one observed signal batch"
        );
    let owners = rows
            .iter()
            .find_map(|row| match &row.event {
                bridge_core::retained_resource_flight::ResourceFlightJournalEventV1::IntentJournaled {
                    owner_snapshot,
                    ..
                } => Some(owner_snapshot),
                _ => None,
            })
            .expect("journaled owner snapshot");
    assert!(owners.contains(&first));
    assert!(owners.contains(&second));
}

#[tokio::test]
async fn legacy_v2_owner_churn_does_not_exhaust_process_journal_host_signal_semantics() {
    let backend = connect_recording(Recorder::new("agent-owner-churn")).await;
    let process = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");
    let observed = process.clone();
    *backend.supervised.lock().unwrap() = Some(process);

    for index in 0..261 {
        let session = bkey(&format!("bridge-owner-churn-{index}"));
        backend.session_entry(&session).await.unwrap();
        backend.release_session_result(&session).await.unwrap();
    }

    backend
        .retire()
        .await
        .expect("owner churn must leave enough capacity for retirement");
    assert!(matches!(
        observed.flight_state().unwrap(),
        bridge_core::resource_flight::ResourceFlightStateV1::Settled { .. }
    ));
    assert!(
        observed.journal_records().unwrap().len() < 512,
        "legacy session membership must not consume durable lifecycle rows"
    );
}

#[tokio::test]
async fn retire_is_idempotent() {
    // A long-lived child (`cat` blocks on stdin). Concurrent/repeated retire
    // calls clone one capability: the first drives and the second joins.
    let mut supervised = OwnedProcessTreeV1::spawn("/bin/cat", &[], None).expect("spawn cat");
    let pid = supervised.pid();
    let mut child = supervised.child_mut();
    let _stdin = child
        .stdin
        .take()
        .ok_or_else(|| BridgeError::agent_crashed("test: stdin unavailable"))
        .unwrap();
    let _stdout = child
        .stdout
        .take()
        .ok_or_else(|| BridgeError::agent_crashed("test: stdout unavailable"))
        .unwrap();
    drop(child);

    let backend = AcpBackend {
        opencode_adapter: false,
        conn: None,
        supervised: Arc::new(StdMutex::new(Some(supervised))),
        stderr_ring: None,
        config: None,
        container_reap: None,
        reaped: Arc::new(AtomicBool::new(false)),
        unavailable: Arc::new(AtomicBool::new(false)),
        dispatch_gate: Arc::new(StdMutex::new(())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        session_catalogs: Arc::new(StdMutex::new(HashMap::new())),
        delivered_redaction_values: Arc::new(StdMutex::new(HashSet::new())),
        session_cfg: Arc::new(StdMutex::new(HashMap::new())),
        pending_turn_meta: StdMutex::new(HashMap::new()),
        pending_turn_liveness: StdMutex::new(HashMap::new()),
        prefix_attestation_capability: PrefixAttestationCapability::default(),
        terminal_evidence_capability: EvidenceCapability::Unsupported,
        policy: Arc::new(StdMutex::new(
            Arc::new(AutoApprovePolicy) as Arc<dyn PolicyEngine>
        )),
        permission_registry: Arc::new(StdMutex::new(None)),
        perm_timeout_ms: Arc::new(AtomicU64::new(120_000)),
        prompt_snapshot_hook: StdMutex::new(None),
        prompt_entry_hook: StdMutex::new(None),
        before_process_redactor_hook: StdMutex::new(None),
        fail_deferred_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_process_owner_attach: Arc::new(AtomicBool::new(false)),
        fail_process_owner_detach: Arc::new(AtomicBool::new(false)),
    };

    assert!(
        unsafe { libc::kill(pid as i32, 0) } == 0,
        "child alive pre-retire"
    );

    backend.retire().await.expect("first retire terminates");
    assert!(
        backend.unavailable.load(Ordering::SeqCst),
        "retirement must close the connection fence before process teardown"
    );
    // The second retirement joins the already-settled process flight.
    backend
        .retire()
        .await
        .expect("second retire joins the same flight");

    // After the first retire the child is terminated (SIGTERM→reap); confirm the
    // pid is no longer a live, signalable process we own.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
    assert!(!alive, "child must be terminated after the first retire");
}

#[tokio::test]
async fn in_process_retire_fences_active_lease_before_next_prompt() {
    let rec = Recorder::new("agent-sess-RETIRED-LEASE");
    let backend = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RETIRED-LEASE");
    backend.ensure_session(&key).await.unwrap();

    backend.retire().await.unwrap();
    let error = match backend.prompt(&key, vec![]).await {
        Err(error) => error,
        Ok(_) => panic!("an active lease must not dispatch after backend retirement"),
    };
    assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::AgentProcess,
        false,
    );
    assert!(
        rec.prompt_log.lock().await.is_empty(),
        "retirement must fence even when the in-process transport remains open"
    );
}

#[tokio::test]
async fn configure_session_applies_effort_at_mint() {
    // A stashed `effort` drives `session/set_config_option` with the advertised
    // effort id and resolved value (`High -> "high"`) at mint.
    let rec = Recorder::new("agent-sess-EFFORT");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-EFFORT");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::High),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.set_config_seen.notified())
        .await
        .expect("set_config_option must reach the agent after session/new");
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("effort".to_string(), "high".to_string())],
        "stashed effort applied as effort=high at mint"
    );
}

#[tokio::test]
async fn effort_error_is_non_fatal() {
    // An unrelated config-option error must be NON-FATAL, and must not trigger
    // unsupported-effort walk-down retries.
    let rec = Recorder::new("agent-sess-EFFORTERR");
    rec.reject_set_config.store(true, Ordering::SeqCst);
    *rec.set_config_error_body.lock().await = "usage_update failed".to_string();
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-EFFORTERR");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::Max),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key)
        .await
        .expect("a set_config_option error must NOT fail session setup (effort is best-effort)");
    // The (erroring) agent still recorded the attempt with the Max -> "max" mapping.
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("effort".to_string(), "max".to_string())],
    );
    // A subsequent prompt still works (connection/session survived the error).
    rec.set_updates(vec![ScriptedUpdate::Text("ok")]).await;
    let mut s = be.prompt(&key, vec![]).await.unwrap();
    assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "ok"));
    assert!(
        matches!(s.next().await, Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn")
    );
}

#[tokio::test]
async fn no_model_option_but_pinned_model_fails_mint() {
    let rec = Recorder::new("agent-sess-NOMODELOPT");
    rec.advertise_model_config.store(false, Ordering::SeqCst);
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        model: Some("haiku".to_string()),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-NOMODELOPT");

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            let reason = diagnostic.causes().join(" ");
            assert!(
                reason.contains("agent recorder advertised no model option"),
                "{reason}"
            );
            assert!(reason.contains("model=haiku"), "{reason}");
        }
        other => {
            panic!("pinned model without advertised model option must fail, got {other:?}")
        }
    }
    assert!(rec.set_config_options.lock().await.is_empty());
}

#[tokio::test]
async fn blocked_current_model_without_pin_fails_mint() {
    let rec = Recorder::new("agent-sess-FABLE-CURRENT");
    *rec.model_config_current.lock().await = "claude-fable-5[1m]".to_string();
    *rec.model_config_values.lock().await = vec![
        "default".to_string(),
        "claude-fable-5[1m]".to_string(),
        "sonnet".to_string(),
    ];
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-FABLE-CURRENT");

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            let reason = diagnostic.causes().join(" ");
            assert!(
                reason.contains("current model=claude-fable-5[1m] is blocked by this bridge"),
                "{reason}"
            );
        }
        other => {
            panic!("blocked current model without a pin must fail, got {other:?}")
        }
    }
    assert!(rec.set_config_options.lock().await.is_empty());
}

#[tokio::test]
async fn blocked_current_model_requires_confirmed_nonblocked_apply_at_mint() {
    let rec = Recorder::new("agent-sess-FABLE-EMPTY-REFRESH");
    *rec.model_config_current.lock().await = "claude-fable-5[1m]".to_string();
    *rec.model_config_values.lock().await = vec![
        "default".to_string(),
        "claude-fable-5[1m]".to_string(),
        "sonnet".to_string(),
    ];
    rec.empty_config_response_on_set
        .store(true, Ordering::SeqCst);
    let cfg = AcpConfig {
        agent_id: "recorder".to_string(),
        model: Some("sonnet".to_string()),
        ..test_config()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-FABLE-EMPTY-REFRESH");

    match be.ensure_session(&key).await {
        Err(error) => {
            let diagnostic = assert_agent_failure(
                &error,
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Model,
                false,
            );
            let reason = diagnostic.causes().join(" ");
            assert!(
                    reason.contains(
                        "could not confirm model=sonnet replaced blocked current model=claude-fable-5[1m]"
                    ),
                    "{reason}"
                );
        }
        other => {
            panic!("blocked current model must require confirmed non-blocked apply, got {other:?}")
        }
    }
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("model".to_string(), "sonnet".to_string())]
    );
    assert!(rec.prompt_log.lock().await.is_empty());
}

#[tokio::test]
async fn effort_configured_but_no_effort_option_warn_skips() {
    let rec = Recorder::new("agent-sess-NOEFFORTOPT");
    rec.advertise_effort_config.store(false, Ordering::SeqCst);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-NOEFFORTOPT");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::High),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key)
        .await
        .expect("missing effort option is a warn+skip, not a mint failure");
    assert!(
        rec.set_config_options.lock().await.is_empty(),
        "no effort option means no set_config_option attempt"
    );
}

#[tokio::test]
async fn effort_walkdown_converges_from_xhigh_to_high() {
    let rec = Recorder::new("agent-sess-WALKDOWN");
    *rec.effort_config_values.lock().await = vec!["high".to_string(), "xhigh".to_string()];
    *rec.reject_set_config_call.lock().await = Some(1);
    *rec.set_config_error_body.lock().await = "Invalid value for effort".to_string();
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-WALKDOWN");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::Max),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key).await.unwrap();

    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[
            ("effort".to_string(), "xhigh".to_string()),
            ("effort".to_string(), "high".to_string())
        ],
        "Max falls back to advertised xhigh, then unsupported xhigh walks down to high"
    );
}

#[tokio::test]
async fn effort_walkdown_stops_on_unrelated_internal_error() {
    let rec = Recorder::new("agent-sess-WALKSTOP");
    *rec.effort_config_values.lock().await = vec!["high".to_string(), "xhigh".to_string()];
    *rec.reject_set_config_call.lock().await = Some(1);
    *rec.set_config_error_body.lock().await = "usage_update failed".to_string();
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-WALKSTOP");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: Some(Effort::Max),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key)
        .await
        .expect("unrelated effort error is non-fatal");

    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("effort".to_string(), "xhigh".to_string())],
        "unrelated -32603 must not retry lower effort levels"
    );
}

#[tokio::test]
async fn effort_resolves_against_refreshed_post_model_options() {
    let rec = Recorder::new("agent-sess-REFRESHED");
    *rec.effort_config_values.lock().await = vec!["low".to_string()];
    *rec.refreshed_effort_values_after_model.lock().await = Some(vec![
        "low".to_string(),
        "medium".to_string(),
        "high".to_string(),
    ]);
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-REFRESHED");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("m".to_string()),
            effort: Some(Effort::High),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key).await.unwrap();

    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[
            ("model".to_string(), "m".to_string()),
            ("effort".to_string(), "high".to_string())
        ],
        "effort must resolve from model's refreshed config_options, not stale session/new options"
    );
}

#[tokio::test]
async fn mint_populates_config_surface_cache_with_refreshed_opts() {
    let rec = Recorder::new("agent-sess-CACHE");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-CACHE");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: Some("m".to_string()),
            effort: Some(Effort::High),
            mode: None,
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&key).await.unwrap();

    let entry = be.session_entry(&key).await.unwrap();
    let surface = entry
        .config_surface
        .lock()
        .expect("config_surface lock")
        .clone()
        .expect("mint must cache the refreshed config surface");
    assert_eq!(select_current(&surface.opts, "model").as_deref(), Some("m"));
    assert_eq!(
        select_current(&surface.opts, "effort").as_deref(),
        Some("high")
    );
}

#[tokio::test]
async fn reconcile_config_on_minted_session_applies_changed_model() {
    let rec = Recorder::new("agent-sess-RECON-MODEL");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RECON-MODEL");

    be.ensure_session(&key).await.unwrap();
    let outcome = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("m".to_string()),
                effort: None,
                mode: None,
            }),
        )
        .await
        .unwrap();

    assert_eq!(outcome, bridge_core::orch::ReconcileOutcome::Applied);
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("model".to_string(), "m".to_string())],
        "warm reconcile must apply the changed model via session/set_config_option"
    );
}

#[tokio::test]
async fn reconcile_config_on_minted_session_rejects_blocked_fable_model() {
    let rec = Recorder::new("agent-sess-RECON-MODEL-ALIAS");
    *rec.model_config_values.lock().await = vec![
        "default".to_string(),
        "sonnet".to_string(),
        "claude-fable-5[1m]".to_string(),
    ];
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RECON-MODEL-ALIAS");

    be.ensure_session(&key).await.unwrap();
    let outcome = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("fable".to_string()),
                effort: None,
                mode: None,
            }),
        )
        .await
        .unwrap();

    assert_eq!(outcome, bridge_core::orch::ReconcileOutcome::NotAdvertised);
    assert!(rec.set_config_options.lock().await.is_empty());
}

#[tokio::test]
async fn reconcile_config_model_without_refreshed_current_is_not_confirmed() {
    let rec = Recorder::new("agent-sess-RECON-MODEL-NO-CURRENT");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RECON-MODEL-NO-CURRENT");

    be.ensure_session(&key).await.unwrap();
    rec.advertise_model_config.store(false, Ordering::SeqCst);
    let outcome = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("m".to_string()),
                effort: None,
                mode: None,
            }),
        )
        .await
        .unwrap();

    assert_eq!(
        outcome,
        bridge_core::orch::ReconcileOutcome::NotAdvertised,
        "warm reconcile must not advance when refreshed options omit model state"
    );
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[("model".to_string(), "m".to_string())],
        "the model apply was attempted before the missing read-back was detected"
    );
}

#[tokio::test]
async fn reconcile_config_unadvertised_model_returns_not_advertised() {
    let rec = Recorder::new("agent-sess-RECON-BADMODEL");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RECON-BADMODEL");

    be.ensure_session(&key).await.unwrap();
    let outcome = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("not-a-model".to_string()),
                effort: None,
                mode: None,
            }),
        )
        .await
        .unwrap();

    assert_eq!(outcome, bridge_core::orch::ReconcileOutcome::NotAdvertised);
    assert!(
        rec.set_config_options.lock().await.is_empty(),
        "unadvertised model must fail before sending set_config_option"
    );
}

#[tokio::test]
async fn issue266_missing_warm_effort_confirmation_is_not_applied() {
    let rec = Recorder::new("agent-sess-warm-effort-missing");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-warm-effort-missing");
    be.ensure_session(&key).await.unwrap();
    rec.advertise_effort_config.store(false, Ordering::SeqCst);
    let result = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: None,
                effort: Some(Effort::High),
                mode: None,
            }),
        )
        .await
        .unwrap();
    assert_eq!(rec.set_config_options.lock().await.len(), 1);
    assert_eq!(result, ReconcileOutcome::NotAdvertised);
}

#[tokio::test]
async fn reconcile_config_refreshes_cache_between_warm_effort_applies() {
    let rec = Recorder::new("agent-sess-RECON-EFFORT");
    let be = connect_recording(rec.clone()).await;
    let key = bkey("bridge-RECON-EFFORT");

    be.ensure_session(&key).await.unwrap();
    let high = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: None,
                effort: Some(Effort::High),
                mode: None,
            }),
        )
        .await
        .unwrap();
    let low = be
        .reconcile_config(
            &key,
            &SessionSpec::from_config(EffectiveConfig {
                model: None,
                effort: Some(Effort::Low),
                mode: None,
            }),
        )
        .await
        .unwrap();

    assert_eq!(high, bridge_core::orch::ReconcileOutcome::Applied);
    assert_eq!(low, bridge_core::orch::ReconcileOutcome::Applied);
    assert_eq!(
        rec.set_config_options.lock().await.as_slice(),
        &[
            ("effort".to_string(), "high".to_string()),
            ("effort".to_string(), "low".to_string())
        ],
        "warm effort reconcile must use the refreshed cache so high then low both apply"
    );
}

#[tokio::test]
async fn forget_session_drops_stash_falls_back_to_static_config() {
    // After `forget_session`, the stash entry is gone, so the NEXT mint falls
    // back to `AcpConfig`'s static mode (here "static-mode") rather than the
    // forgotten stashed mode. Uses two DIFFERENT bridge keys (a mint is once-per
    // key), proving the fallback path for an unconfigured session.
    let rec = Recorder::new("agent-sess-FORGET");
    let be = connect_recording_with(rec.clone(), test_config_with_mode("static-mode")).await;
    let configured = bkey("bridge-FORGET-cfg");
    let forgotten = bkey("bridge-FORGET-gone");

    // A configured session uses its stashed mode.
    be.configure_session(
        &configured,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: None,
            mode: Some("stashed-mode".to_string()),
        }),
    )
    .await
    .unwrap();
    be.ensure_session(&configured).await.unwrap();

    // Configure then FORGET a second session → its next mint has no stash entry
    // and falls back to the static config mode.
    be.configure_session(
        &forgotten,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: None,
            mode: Some("doomed-mode".to_string()),
        }),
    )
    .await
    .unwrap();
    be.forget_session(&forgotten).await;
    be.ensure_session(&forgotten).await.unwrap();

    let modes = rec.set_modes.lock().await.clone();
    assert!(
        modes.contains(&"stashed-mode".to_string()),
        "configured session used its stashed mode, got {modes:?}"
    );
    assert!(
        modes.contains(&"static-mode".to_string()),
        "forgotten session fell back to the static config mode, got {modes:?}"
    );
    assert!(
        !modes.contains(&"doomed-mode".to_string()),
        "the forgotten stash entry must NOT drive set_mode, got {modes:?}"
    );
}

#[tokio::test]
async fn release_session_removes_both_sessions_and_cfg_entries() {
    let rec = Recorder::new("agent-sess-RELEASE");
    let be = connect_recording(rec).await;
    let s = SessionId::parse("ctx-x-g0").unwrap();
    be.configure_session(&s, &SessionSpec::from_config(Default::default()))
        .await
        .unwrap();
    let _ = be.session_entry(&s).await.unwrap();
    be.release_session(&s).await;
    assert!(
        be.session_cfg.lock().unwrap().get(&s).is_none(),
        "cfg stash removed"
    );
    assert!(
        be.sessions.lock().await.get(&s).is_none(),
        "agent session removed"
    );
}

#[tokio::test]
async fn observed_cancel_is_persistence_first_and_records_teardown() {
    let rec = Recorder::new("agent-sess-CANCEL-OBSERVED");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CANCEL-OBSERVED");
    backend.ensure_session(&session).await.unwrap();

    let rejecting = Arc::new(RejectOnRecord {
        count: AtomicU64::new(0),
        reject_at: 1,
    });
    assert_eq!(
        backend.cancel_observed(&session, rejecting).await,
        Err(BridgeError::StoreFailure)
    );
    assert!(
        rec.cancels.lock().await.is_empty(),
        "cancel must not dispatch when Teardown Started cannot persist"
    );

    let observer = Arc::new(InMemoryDiagnosticObserver::new(4).unwrap());
    backend
        .cancel_observed(&session, observer.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("observed cancel must reach the agent");
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().phase(), DiagnosticPhase::Teardown);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
}

#[tokio::test]
async fn observed_forget_is_persistence_first_and_clears_only_forget_state() {
    let backend = connect_recording(Recorder::new("agent-sess-FORGET-OBSERVED")).await;
    let session = bkey("bridge-FORGET-OBSERVED");
    backend
        .configure_session(&session, &SessionSpec::from_config(Default::default()))
        .await
        .unwrap();
    backend
        .configure_turn(
            &session,
            turn_meta("ctx-forget-observed", 1, "op-forget-observed"),
        )
        .await;
    let entry = backend.session_entry(&session).await.unwrap();

    let rejecting = Arc::new(RejectOnRecord {
        count: AtomicU64::new(0),
        reject_at: 1,
    });
    assert_eq!(
        backend.forget_session_observed(&session, rejecting).await,
        Err(BridgeError::StoreFailure)
    );
    assert!(backend.session_cfg.lock().unwrap().contains_key(&session));
    assert!(backend.take_pending_turn_meta(&session).is_some());
    backend
        .configure_turn(
            &session,
            turn_meta("ctx-forget-observed", 2, "op-forget-observed-2"),
        )
        .await;

    let observer = Arc::new(InMemoryDiagnosticObserver::new(4).unwrap());
    backend
        .forget_session_observed(&session, observer.clone())
        .await
        .unwrap();
    assert!(!backend.session_cfg.lock().unwrap().contains_key(&session));
    assert!(backend.take_pending_turn_meta(&session).is_none());
    assert!(
        Arc::ptr_eq(&entry, &backend.session_entry(&session).await.unwrap()),
        "forget must not release the live ACP session"
    );
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
}

#[tokio::test]
async fn release_session_clears_pending_turn_meta() {
    let rec = Recorder::new("agent-sess-RELEASE-META");
    let be = connect_recording(rec).await;
    let s = SessionId::parse("ctx-release-meta-g0").unwrap();
    be.configure_turn(&s, turn_meta("ctx-release-meta", 1, "op-release-meta"))
        .await;

    be.release_session(&s).await;

    assert!(
        be.take_pending_turn_meta(&s).is_none(),
        "release_session removes pending turn metadata"
    );
}

// ── session/close on release ──────────────────────────────────────────────

/// Round-trip one request through the recording agent. Its dispatch loop
/// handles frames in arrival order, so every frame the backend sent before
/// this call (in particular any `session/close`) is recorded on return.
async fn settle_recording_agent(backend: &AcpBackend) {
    backend
        .cx()
        .expect("recording backend is connected")
        .send_request(AuthenticateRequest::new(AuthMethodId::new("settle")))
        .block_task()
        .await
        .expect("recording agent answers the settle round trip");
}

/// Stash config and turn metadata, then mint, so every map a release must
/// clear holds an entry for `session`.
async fn mint_with_bridge_state(backend: &AcpBackend, session: &SessionId) -> AgentSessionId {
    backend
        .configure_session(session, &SessionSpec::from_config(Default::default()))
        .await
        .unwrap();
    backend
        .configure_turn(session, turn_meta("ctx-close", 1, "op-close"))
        .await;
    let agent_id = backend.ensure_session(session).await.unwrap();
    assert!(backend.sessions.lock().await.contains_key(session));
    assert!(backend.session_cfg.lock().unwrap().contains_key(session));
    assert!(backend.session_catalog(session).is_some());
    assert!(backend
        .pending_turn_meta
        .lock()
        .unwrap()
        .contains_key(session));
    agent_id
}

async fn assert_bridge_state_released(backend: &AcpBackend, session: &SessionId) {
    assert!(
        backend.sessions.lock().await.get(session).is_none(),
        "agent session entry removed"
    );
    assert!(
        backend.session_cfg.lock().unwrap().get(session).is_none(),
        "cfg stash removed"
    );
    assert!(
        backend.session_catalog(session).is_none(),
        "session catalog removed"
    );
    assert!(
        backend.take_pending_turn_meta(session).is_none(),
        "pending turn metadata removed"
    );
}

/// Mint and release one session, returning its agent id. The positive
/// control for a test whose subject must NOT be closed: it shows that a
/// release on this very connection does reach `Recorder::closes`.
async fn release_control_session(backend: &AcpBackend, key: &str) -> String {
    let session = bkey(key);
    let agent_id = backend.ensure_session(&session).await.unwrap();
    backend.release_session_result(&session).await.unwrap();
    agent_id.0.to_string()
}

/// Wait until the agent has recorded `count` `session/cancel` frames. A
/// count, because `Recorder::cancel_seen` keeps a permit for every cancel,
/// including the one an earlier control release sent.
async fn cancels_recorded(rec: &Recorder, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while rec.cancels.lock().await.len() < count {
            rec.cancel_seen.notified().await;
        }
    })
    .await
    .expect("session/cancel must reach the agent");
}

/// Wait until the agent has recorded `count` `session/close` frames, for a
/// close sent by a task the test cannot join.
async fn closes_recorded(rec: &Recorder, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while rec.closes.lock().await.len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("session/close must reach the agent");
}

/// Wait until a release running elsewhere has taken `session` out of the
/// session map, which it does before it waits on anything to close.
async fn unpublished(backend: &AcpBackend, session: &SessionId) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while backend.sessions.lock().await.contains_key(session) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("release must unpublish the session");
}

type Mint = tokio::task::JoinHandle<Result<AgentSessionId, BridgeError>>;

/// Start a mint for `session` and park it in its mode configuration:
/// `session/new` has answered, so the agent-side session exists, but
/// nothing is published. Returns the mint with the id it is holding. The
/// agent's dispatch loop stays parked with it until [`open_mode_gate`].
async fn mint_parked_in_mode_setup(
    backend: &Arc<AcpBackend>,
    rec: &Recorder,
    session: &SessionId,
) -> (Mint, String) {
    let configured = rec.set_modes.lock().await.len();
    rec.gate_set_mode.store(true, Ordering::SeqCst);
    let mint = {
        let backend = Arc::clone(backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while rec.set_modes.lock().await.len() <= configured {
            rec.set_mode_seen.notified().await;
        }
    })
    .await
    .expect("the mint must reach its mode configuration");
    let minted = rec.new_session_calls.load(Ordering::SeqCst);
    (mint, format!("{}-{minted}", rec.minted_id))
}

fn open_mode_gate(rec: &Recorder) {
    rec.gate_set_mode.store(false, Ordering::SeqCst);
    rec.set_mode_gate.notify_one();
}

/// A recording backend whose agent advertises close, mints unique ids,
/// and has a mode to configure, so that a mint can be parked mid-setup.
async fn connect_closing_with_mode(rec: &Recorder, cancel_grace: Duration) -> Arc<AcpBackend> {
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    Arc::new(
        connect_recording_with(
            rec.clone(),
            AcpConfig {
                cancel_grace,
                ..test_config_with_mode("mode")
            },
        )
        .await,
    )
}

fn spawn_release(
    backend: &Arc<AcpBackend>,
    session: &SessionId,
) -> tokio::task::JoinHandle<Result<BackendCleanupDispositionV1, BridgeError>> {
    let backend = Arc::clone(backend);
    let session = session.clone();
    tokio::spawn(async move { backend.release_session_checked(&session).await })
}

const CLOSE_FINGERPRINT: i64 = 7;

/// Unpublish `session` the way release does, and return its entry with
/// the means of closing it. `dispatch_delay` is taken before each request.
async fn unpublish_for_close(
    backend: &AcpBackend,
    session: &SessionId,
    grace: Duration,
    dispatch_delay: Option<Duration>,
) -> (Arc<AgentSession>, SessionCloser) {
    let entry = backend
        .sessions
        .lock()
        .await
        .remove(session)
        .expect("the session has an entry to release");
    entry.mark_released();
    let closer = SessionCloser {
        grace,
        owner_key_fingerprint: CLOSE_FINGERPRINT,
        dispatch_delay,
        ..backend
            .session_closer(session)
            .expect("the recording agent advertises close")
    };
    (entry, closer)
}

/// [`unpublish_for_close`], then run the close flight and return its
/// typed outcomes.
async fn close_flight(
    backend: &AcpBackend,
    session: &SessionId,
    grace: Duration,
    dispatched: oneshot::Sender<()>,
) -> Vec<AcpTraceEvent> {
    let (entry, closer) = unpublish_for_close(backend, session, grace, None).await;
    let deadline = tokio::time::Instant::now() + grace;
    let flight = closer.close_released(entry, deadline, dispatched);
    tokio::time::timeout(grace + Duration::from_secs(5), flight)
        .await
        .expect("a close flight must end when nothing holds its closes back")
}

/// [`close_flight`] for a caller that does not watch the dispatch signal.
async fn close_flight_outcomes(
    backend: &AcpBackend,
    session: &SessionId,
    grace: Duration,
) -> Vec<AcpTraceEvent> {
    let (dispatched, _dispatch_settled) = oneshot::channel();
    close_flight(backend, session, grace, dispatched).await
}

type Prompt = tokio::task::JoinHandle<Result<BackendStream, BridgeError>>;

/// Start a prompt for `session` and park it in its `block_at`-th
/// lifecycle record. On a session that is already minted, the fourth
/// record is the last of the reuse path, made once the prompt has
/// selected its agent session and before it queues for the turn lock; the
/// fifth is `PromptStart`, made under the turn lock and before anything
/// is installed for the turn; the eighth is the completion of
/// `PromptStream`, made by the driver once the turn's result is terminal
/// and its route is gone, still under the turn lock. Returns the prompt
/// with what resumes it.
async fn prompt_parked_at_record(
    backend: &Arc<AcpBackend>,
    session: &SessionId,
    block_at: u64,
) -> (Prompt, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let observer = Arc::new(BlockOnRecord {
        count: AtomicU64::new(0),
        block_at,
        entered: Arc::clone(&entered),
        release: Arc::clone(&resume),
    });
    let prompt = {
        let backend = Arc::clone(backend);
        let session = session.clone();
        tokio::spawn(async move {
            backend
                .prompt_with_observers(
                    &session,
                    vec![],
                    BackendObservers::diagnostic_only(observer),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("the prompt must reach the record it parks in");
    (prompt, resume)
}

/// The failure of a prompt that lost its agent session to a release.
async fn assert_refused_as_released(prompt: Prompt) {
    let error = tokio::time::timeout(Duration::from_secs(2), prompt)
        .await
        .expect("a prompt that lost to release must settle")
        .unwrap()
        .err()
        .expect("a prompt must not start on a session that is being released");
    let diagnostic = assert_agent_failure(
        &error,
        DiagnosticPhase::PromptStart,
        DiagnosticFailureClass::Canceled,
        false,
    );
    assert_eq!(
        diagnostic.code().as_str(),
        "acp.prompt_start.session_released"
    );
}

#[tokio::test]
async fn release_sends_session_close_when_agent_advertises_close() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE");
    let agent_id = backend.ensure_session(&session).await.unwrap();

    backend.release_session_result(&session).await.unwrap();

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![agent_id.0.to_string()],
        "release must close exactly the minted agent session"
    );
    assert_eq!(
        *rec.teardown_log.lock().await,
        vec!["cancel:agent-sess-CLOSE", "close:agent-sess-CLOSE"],
        "session/close must follow session/cancel"
    );

    // The same bridge key mints a fresh agent session afterwards.
    backend.ensure_session(&session).await.unwrap();
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 2);
    settle_recording_agent(&backend).await;
    assert_eq!(
        rec.closes.lock().await.len(),
        1,
        "re-minting the released key must not close anything"
    );
}

#[tokio::test]
async fn release_does_not_send_session_close_when_capability_absent() {
    async fn closes_after_release(advertise_close: bool) -> Vec<String> {
        let rec = Recorder::new("agent-sess-CLOSE-CAP");
        rec.advertise_close.store(advertise_close, Ordering::SeqCst);
        let backend = connect_recording(rec.clone()).await;
        let session = bkey("bridge-CLOSE-CAP");
        backend.ensure_session(&session).await.unwrap();
        backend.release_session_result(&session).await.unwrap();
        settle_recording_agent(&backend).await;
        let closes = rec.closes.lock().await.clone();
        closes
    }

    assert_eq!(
        closes_after_release(true).await,
        ["agent-sess-CLOSE-CAP"],
        "control: the same flow closes when the capability is advertised"
    );
    assert!(
        closes_after_release(false).await.is_empty(),
        "an agent that did not advertise close must never receive session/close"
    );
}

#[tokio::test]
async fn release_without_minted_session_sends_no_close() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-UNMINTED");
    let backend = connect_recording(rec.clone()).await;
    // One key the backend has never seen, one with an entry but no mint.
    let unseen = bkey("bridge-CLOSE-UNSEEN");
    let unminted = bkey("bridge-CLOSE-UNMINTED");
    let _ = backend.session_entry(&unminted).await.unwrap();

    backend.release_session_result(&unseen).await.unwrap();
    backend.release_session_result(&unminted).await.unwrap();

    settle_recording_agent(&backend).await;
    assert!(
        rec.closes.lock().await.is_empty(),
        "there is no agent session to close before one is minted"
    );
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        0,
        "release must not mint an agent session just to close it"
    );

    let control_id = release_control_session(&backend, "bridge-CLOSE-MINTED").await;
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec![control_id]);
}

#[tokio::test]
async fn release_returns_ok_when_session_close_errors() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-ERR");
    rec.reject_close.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-ERR");
    let agent_id = mint_with_bridge_state(&backend, &session).await;

    assert_eq!(
        backend.release_session_checked(&session).await,
        Ok(BackendCleanupDispositionV1::Complete),
        "a rejected session/close must not fail release"
    );

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![agent_id.0.to_string()],
        "the close was sent and it was the agent that rejected it"
    );
    assert_bridge_state_released(&backend, &session).await;
}

#[tokio::test]
async fn release_is_bounded_when_session_close_never_answers() {
    let grace = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-HANG");
    rec.hang_close.store(true, Ordering::SeqCst);
    let backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: grace,
            ..test_config()
        },
    )
    .await;
    let session = bkey("bridge-CLOSE-HANG");
    let agent_id = mint_with_bridge_state(&backend, &session).await;

    // With the clock paused, time advances only once every task is idle,
    // so a release that waited on the missing answer would be seen to
    // take the whole cancel grace.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(grace * 10, backend.release_session_checked(&session))
        .await
        .expect("an unanswered session/close must not hang release");
    let waited = started.elapsed();
    tokio::time::resume();

    assert_eq!(result, Ok(BackendCleanupDispositionV1::Complete));
    assert!(
        waited < grace,
        "release waited {waited:?} on an answer that never comes; \
             the {grace:?} cancel grace bounds the close flight, not the caller"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec![agent_id.0.to_string()]);
    assert_bridge_state_released(&backend, &session).await;
}

#[tokio::test]
async fn repeated_release_sends_one_close() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-ONCE");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);

    // Sequential: the second release finds nothing left to close.
    let sequential = bkey("bridge-CLOSE-ONCE-SEQUENTIAL");
    let sequential_id = backend.ensure_session(&sequential).await.unwrap();
    backend.release_session_result(&sequential).await.unwrap();
    backend.release_session_result(&sequential).await.unwrap();

    // Concurrent: both releases park on the session map before either has
    // looked the entry up, so they contend for the same minted session.
    let concurrent = bkey("bridge-CLOSE-ONCE-CONCURRENT");
    let concurrent_id = backend.ensure_session(&concurrent).await.unwrap();
    let parked = backend.sessions.lock().await;
    let releases = [(); 2].map(|()| {
        let backend = Arc::clone(&backend);
        let session = concurrent.clone();
        tokio::spawn(async move { backend.release_session_checked(&session).await })
    });
    tokio::task::yield_now().await;
    drop(parked);
    for release in releases {
        release.await.unwrap().unwrap();
    }

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![sequential_id.0.to_string(), concurrent_id.0.to_string()],
        "each agent session is closed exactly once however often it is released"
    );
}

#[tokio::test]
async fn release_closes_every_agent_session_for_the_bridge_session() {
    // A rejected mode abandons the first minted id before it is published;
    // the retry mints a second agent session for the same bridge session.
    let rec = Recorder::advertising_close("agent-sess-CLOSE-EVERY");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.reject_set_mode.store(true, Ordering::SeqCst);
    let backend = connect_recording_with(rec.clone(), test_config_with_mode("mode")).await;
    let session = bkey("bridge-CLOSE-EVERY");
    backend
        .ensure_session(&session)
        .await
        .expect_err("the rejected mode fails the first mint");
    rec.reject_set_mode.store(false, Ordering::SeqCst);
    let published = backend.ensure_session(&session).await.unwrap();
    assert_eq!(published.0.as_ref(), "agent-sess-CLOSE-EVERY-2");

    backend.release_session_result(&session).await.unwrap();

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["agent-sess-CLOSE-EVERY-1", "agent-sess-CLOSE-EVERY-2"],
        "the abandoned agent session is closed along with the published one"
    );
}

#[tokio::test]
async fn release_closes_a_session_whose_mint_settles_within_the_grace() {
    // Whether the agent accepts or rejects the mode, the mint settles
    // while release is waiting for it, and release closes what it minted.
    for reject_mode in [false, true] {
        let rec = Recorder::advertising_close("agent-sess-CLOSE-MINTING");
        let backend = connect_closing_with_mode(&rec, DEFAULT_CANCEL_GRACE).await;
        let control_id = release_control_session(&backend, "bridge-CLOSE-MINTING-CONTROL").await;
        let session = bkey("bridge-CLOSE-MINTING");
        rec.reject_set_mode.store(reject_mode, Ordering::SeqCst);
        let (mint, minting_id) = mint_parked_in_mode_setup(&backend, &rec, &session).await;

        let mut release = spawn_release(&backend, &session);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut release)
                .await
                .is_err(),
            "release must wait for a mint that can still settle within the cancel grace"
        );

        open_mode_gate(&rec);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), release)
                .await
                .expect("release completes once the mint has settled")
                .unwrap(),
            Ok(BackendCleanupDispositionV1::Complete)
        );
        mint.await
            .unwrap()
            .expect_err("a mint that release overtook must not hand out its session");
        assert_bridge_state_released(&backend, &session).await;
        settle_recording_agent(&backend).await;
        assert_eq!(
            *rec.closes.lock().await,
            vec![control_id, minting_id],
            "reject_mode={reject_mode}: the session minted during release is closed exactly once"
        );
    }
}

#[tokio::test]
async fn repeated_release_closes_a_session_minted_during_release_once() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-MINTING-ONCE");
    let backend = connect_closing_with_mode(&rec, DEFAULT_CANCEL_GRACE).await;
    let control_id = release_control_session(&backend, "bridge-CLOSE-MINTING-ONCE-CONTROL").await;
    let session = bkey("bridge-CLOSE-MINTING-ONCE");
    let (mint, minting_id) = mint_parked_in_mode_setup(&backend, &rec, &session).await;

    let first = spawn_release(&backend, &session);
    unpublished(&backend, &session).await;
    // The first release owns the mint and is waiting for it. A second one
    // finds nothing of its own to close, and so nothing to wait for.
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(1),
            backend.release_session_checked(&session)
        )
        .await
        .expect("a repeated release must not wait for the first release's mint"),
        Ok(BackendCleanupDispositionV1::Complete)
    );
    assert!(!first.is_finished());

    open_mode_gate(&rec);
    first.await.unwrap().unwrap();
    mint.await.unwrap().unwrap_err();
    backend.release_session_result(&session).await.unwrap();

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id, minting_id],
        "the session is closed once, by the release that unpublished its entry"
    );
}

#[tokio::test]
async fn caller_queued_behind_a_released_mint_neither_mints_nor_reuses() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-QUEUED");
    let backend = connect_closing_with_mode(&rec, DEFAULT_CANCEL_GRACE).await;
    let control_id = release_control_session(&backend, "bridge-CLOSE-QUEUED-CONTROL").await;
    let session = bkey("bridge-CLOSE-QUEUED");
    let (mint, minting_id) = mint_parked_in_mode_setup(&backend, &rec, &session).await;
    // A second caller for the same entry, queued on the mint in flight.
    let queued = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    tokio::task::yield_now().await;
    assert!(!queued.is_finished());

    let release = spawn_release(&backend, &session);
    unpublished(&backend, &session).await;
    open_mode_gate(&rec);
    release.await.unwrap().unwrap();
    mint.await.unwrap().unwrap_err();
    queued
        .await
        .unwrap()
        .expect_err("a caller queued for a released entry must not be handed a session");

    settle_recording_agent(&backend).await;
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        2,
        "the queued caller must not mint for the released entry"
    );
    assert_eq!(*rec.closes.lock().await, vec![control_id, minting_id]);
    assert_bridge_state_released(&backend, &session).await;
}

#[tokio::test]
async fn fresh_mint_for_a_released_key_is_not_closed_by_the_old_release() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-REMINT");
    let backend = connect_closing_with_mode(&rec, DEFAULT_CANCEL_GRACE).await;
    let control_id = release_control_session(&backend, "bridge-CLOSE-REMINT-CONTROL").await;
    let session = bkey("bridge-CLOSE-REMINT");
    let (old_mint, old_id) = mint_parked_in_mode_setup(&backend, &rec, &session).await;

    // The key is free again as soon as release has unpublished the entry,
    // while that release still waits on the old mint.
    let release = spawn_release(&backend, &session);
    unpublished(&backend, &session).await;
    let fresh_mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };

    open_mode_gate(&rec);
    release.await.unwrap().unwrap();
    old_mint.await.unwrap().unwrap_err();
    let fresh_id = fresh_mint
        .await
        .unwrap()
        .expect("a fresh mint for the released key must succeed");
    assert_ne!(fresh_id.0.as_ref(), old_id);

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id.clone(), old_id.clone()],
        "the old release closes the old mint and nothing else"
    );
    assert_eq!(
        backend.ensure_session(&session).await.unwrap(),
        fresh_id,
        "the fresh session is the one the key resolves to"
    );
    assert!(backend.session_catalog(&session).is_some());

    // Its own release is what closes the fresh session.
    backend.release_session_result(&session).await.unwrap();
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id, old_id, fresh_id.0.to_string()]
    );
}

#[tokio::test]
async fn release_gives_up_on_a_mint_that_outlives_the_grace() {
    let grace = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-LATE-MINT");
    let backend = connect_closing_with_mode(&rec, grace).await;
    let control_id = release_control_session(&backend, "bridge-CLOSE-LATE-MINT-CONTROL").await;
    let session = bkey("bridge-CLOSE-LATE-MINT");
    let (mint, minting_id) = mint_parked_in_mode_setup(&backend, &rec, &session).await;

    // With the clock paused, time advances only once every task is idle:
    // release waits on the parked mint until the grace is spent.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(grace * 10, backend.release_session_checked(&session))
        .await
        .expect("a mint that does not settle must not hang release");
    let waited = started.elapsed();
    tokio::time::resume();

    assert_eq!(result, Ok(BackendCleanupDispositionV1::Complete));
    assert!(
        (grace..grace * 2).contains(&waited),
        "release waited {waited:?} for the mint; it must wait out the \
             {grace:?} cancel grace and no longer"
    );
    assert_bridge_state_released(&backend, &session).await;

    // The mint settles after its release has gone. It must not become a
    // session anyone can use, and what it minted must not be left open.
    open_mode_gate(&rec);
    mint.await
        .unwrap()
        .expect_err("a mint that outlived its release must not hand out its session");
    closes_recorded(&rec, 2).await;
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id, minting_id.clone()],
        "the late mint closes what it minted, exactly once"
    );
    assert_bridge_state_released(&backend, &session).await;

    let fresh_id = backend.ensure_session(&session).await.unwrap();
    assert_ne!(fresh_id.0.as_ref(), minting_id);
    settle_recording_agent(&backend).await;
    assert_eq!(
        rec.closes.lock().await.len(),
        2,
        "re-minting the released key must not close anything"
    );
}

#[tokio::test]
async fn no_close_after_retire() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-RETIRED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-RETIRED");
    mint_with_bridge_state(&backend, &session).await;
    // While the connection is usable, release closes.
    let control_id = release_control_session(&backend, "bridge-CLOSE-RETIRED-CONTROL").await;

    backend.retire().await.unwrap();
    assert_eq!(
        backend.release_session_checked(&session).await,
        Ok(BackendCleanupDispositionV1::Complete),
        "a close skipped after retirement is not a release failure"
    );

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id],
        "nothing is closed once the connection is retired"
    );
    assert_bridge_state_released(&backend, &session).await;
}

#[tokio::test]
async fn release_closes_only_after_the_cancelled_turn_settles() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-TURN");
    // The turn stays open until the test opens the gate, however early the
    // agent sees the cancel.
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let session = bkey("bridge-CLOSE-TURN");
    let mut stream = backend.prompt(&session, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("the turn must be in flight before release");

    let release = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.release_session_checked(&session).await })
    };
    cancels_recorded(&rec, 1).await;
    settle_recording_agent(&backend).await;
    assert!(
        rec.closes.lock().await.is_empty(),
        "session/close must not race a turn that is still unwinding"
    );
    assert!(
        !release.is_finished(),
        "release waits, within its grace, for the close to go out"
    );

    rec.prompt_gate.notify_one();
    while stream.next().await.is_some() {}
    tokio::time::timeout(Duration::from_secs(2), release)
        .await
        .expect("release completes once the turn has settled")
        .unwrap()
        .unwrap();
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.teardown_log.lock().await,
        vec![
            "cancel:agent-sess-CLOSE-TURN",
            "close:agent-sess-CLOSE-TURN"
        ]
    );
}

#[tokio::test]
async fn release_after_retire_does_not_wait_for_an_open_turn() {
    // Default five-second cancel grace: waiting for the turn would outlast
    // the one-second bound below.
    let rec = Recorder::advertising_close("agent-sess-CLOSE-RETIRED-TURN");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let control_id = release_control_session(&backend, "bridge-CLOSE-RETIRED-TURN-CONTROL").await;
    let session = bkey("bridge-CLOSE-RETIRED-TURN");
    let mut stream = backend.prompt(&session, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("the turn must be in flight before retirement");
    // In-process there is no child for retirement to kill, so the turn and
    // its lock outlive the fence.
    backend.retire().await.unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        backend.release_session_checked(&session),
    )
    .await
    .expect("a retired connection has nothing to close, so nothing to wait for");

    assert_eq!(result, Ok(BackendCleanupDispositionV1::Complete));
    rec.prompt_gate.notify_one();
    while stream.next().await.is_some() {}
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec![control_id]);
}

#[tokio::test]
async fn release_does_not_close_when_retired_while_the_turn_settles() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-RETIRING");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.gate_prompt.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let control_id = release_control_session(&backend, "bridge-CLOSE-RETIRING-CONTROL").await;
    let session = bkey("bridge-CLOSE-RETIRING");
    let mut stream = backend.prompt(&session, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("the turn must be in flight before release");

    let release = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.release_session_checked(&session).await })
    };
    // The control's cancel plus this one. The round trip then lets release
    // reach its wait for the turn before the fence closes underneath it.
    cancels_recorded(&rec, 2).await;
    settle_recording_agent(&backend).await;
    backend.retire().await.unwrap();
    rec.prompt_gate.notify_one();
    while stream.next().await.is_some() {}

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), release)
            .await
            .expect("release completes once the turn has settled")
            .unwrap(),
        Ok(BackendCleanupDispositionV1::Complete)
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id],
        "nothing is sent on a connection retired during the wait"
    );
}

#[tokio::test]
async fn release_does_not_close_a_session_whose_stuck_turn_is_escalated() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-STUCK");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    // The agent sees the cancel and then never ends the turn.
    rec.wait_cancel_before_respond.store(true, Ordering::SeqCst);
    rec.hang_after_cancel.store(true, Ordering::SeqCst);
    let backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            cancel_grace: Duration::from_millis(100),
            ..test_config()
        },
    )
    .await;
    let control_id = release_control_session(&backend, "bridge-CLOSE-STUCK-CONTROL").await;
    let session = bkey("bridge-CLOSE-STUCK");
    let mut stream = backend.prompt(&session, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("the turn must be in flight before release");

    let result = tokio::time::timeout(
        Duration::from_secs(2),
        backend.release_session_checked(&session),
    )
    .await
    .expect("an unsettled turn must not hold release past the cancel grace");

    assert_eq!(result, Ok(BackendCleanupDispositionV1::Complete));
    // The turn ends only when the cancel watcher escalates. That fences
    // the connection, which is what ends the close: the grace alone
    // would leave it pending.
    while stream.next().await.is_some() {}
    assert!(
        backend.unavailable.load(Ordering::SeqCst),
        "a turn that ignores its cancel is escalated, fencing the connection"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id],
        "no session/close is sent once escalation has fenced the connection"
    );
}

#[tokio::test]
async fn prompt_that_selected_a_session_does_not_start_after_its_release() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-SELECTED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let session = bkey("bridge-CLOSE-SELECTED");
    let agent_id = backend.ensure_session(&session).await.unwrap();
    let agent_id = agent_id.0.to_string();
    // The prompt has picked the minted session to reuse and is not yet in
    // line for the turn lock.
    let (prompt, resume) = prompt_parked_at_record(&backend, &session, 4).await;

    // Release runs to its end: cancel, removal, and the close.
    assert_eq!(
        backend.release_session_checked(&session).await,
        Ok(BackendCleanupDispositionV1::Complete)
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.teardown_log.lock().await,
        vec![format!("cancel:{agent_id}"), format!("close:{agent_id}")]
    );

    resume.notify_one();
    assert_refused_as_released(prompt).await;
    settle_recording_agent(&backend).await;
    assert!(
        rec.prompt_log.lock().await.is_empty(),
        "no session/prompt may reach a session after its release began"
    );
    assert_eq!(
        *rec.closes.lock().await,
        vec![agent_id.clone()],
        "the released session is closed exactly once"
    );

    // The next call for the key mints a fresh session and runs its turn there.
    let mut stream = backend.prompt(&session, vec![]).await.unwrap();
    while stream.next().await.is_some() {}
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 2);
    assert_ne!(
        backend.ensure_session(&session).await.unwrap().0.as_ref(),
        agent_id
    );
    assert_eq!(rec.prompt_log.lock().await.as_slice(), &["start", "end"]);
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec![agent_id]);
}

#[tokio::test]
async fn prompt_queued_on_a_released_session_is_refused_while_its_close_is_unanswered() {
    let grace = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-UNANSWERED-QUEUED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    // The agent takes the close and keeps its answer back.
    rec.hang_close.store(true, Ordering::SeqCst);
    let backend = Arc::new(
        connect_recording_with(
            rec.clone(),
            AcpConfig {
                cancel_grace: grace,
                ..test_config()
            },
        )
        .await,
    );
    let session = bkey("bridge-CLOSE-UNANSWERED-QUEUED");
    let agent_id = backend.ensure_session(&session).await.unwrap();
    let agent_id = agent_id.0.to_string();
    // The prompt has picked the minted session to reuse and is not yet in
    // line for the turn lock.
    let (prompt, resume) = prompt_parked_at_record(&backend, &session, 4).await;

    // With the clock paused, time advances only once every task is idle:
    // a prompt held behind the flight's wait for the answer would be seen
    // to take the whole grace.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    assert_eq!(
        backend.release_session_checked(&session).await,
        Ok(BackendCleanupDispositionV1::Complete)
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![agent_id.clone()],
        "the close is with the agent, which has not answered it"
    );
    resume.notify_one();
    assert_refused_as_released(prompt).await;
    let waited = started.elapsed();
    tokio::time::resume();

    assert!(
        waited < grace,
        "the prompt was refused only after {waited:?}; the close flight \
             holds the turn lock to send its close, not for the {grace:?} it \
             then waits on the answer"
    );
    settle_recording_agent(&backend).await;
    assert!(
        rec.prompt_log.lock().await.is_empty(),
        "no session/prompt may reach a session after its release began"
    );
    assert_eq!(
        *rec.closes.lock().await,
        vec![agent_id],
        "the released session is closed exactly once"
    );
}

#[tokio::test]
async fn prompt_holding_the_turn_lock_does_not_start_once_release_begins() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-ADMITTING");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let session = bkey("bridge-CLOSE-ADMITTING");
    let agent_id = backend.ensure_session(&session).await.unwrap();
    let agent_id = agent_id.0.to_string();
    // The prompt owns the turn lock and has installed nothing for its turn.
    let (prompt, resume) = prompt_parked_at_record(&backend, &session, 5).await;

    // Release's cancel finds no turn on the wire, and its close waits for
    // the turn lock the prompt is holding.
    let release = spawn_release(&backend, &session);
    unpublished(&backend, &session).await;
    cancels_recorded(&rec, 1).await;
    settle_recording_agent(&backend).await;
    assert!(rec.closes.lock().await.is_empty());
    assert!(!release.is_finished());

    resume.notify_one();
    assert_refused_as_released(prompt).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), release)
            .await
            .expect("release closes once the refused prompt lets go of the turn lock")
            .unwrap(),
        Ok(BackendCleanupDispositionV1::Complete)
    );
    settle_recording_agent(&backend).await;
    assert!(
        rec.prompt_log.lock().await.is_empty(),
        "no session/prompt may reach a session after its release began"
    );
    assert_eq!(
        *rec.teardown_log.lock().await,
        vec![format!("cancel:{agent_id}"), format!("close:{agent_id}")]
    );

    let fresh_id = backend.ensure_session(&session).await.unwrap();
    assert_ne!(fresh_id.0.as_ref(), agent_id);
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 2);
}

/// A recording backend with a short cancel grace, holding a minted
/// `session` for a test to release and a minted `sibling` whose turns
/// show that the adapter is still serving its other sessions. Returns
/// the backend with `session`'s agent id.
async fn connect_closing_beside_a_sibling(
    rec: &Recorder,
    grace: Duration,
    session: &SessionId,
    sibling: &SessionId,
) -> (Arc<AcpBackend>, String) {
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(
        connect_recording_with(
            rec.clone(),
            AcpConfig {
                cancel_grace: grace,
                ..test_config()
            },
        )
        .await,
    );
    backend.ensure_session(sibling).await.unwrap();
    let agent_id = backend.ensure_session(session).await.unwrap();
    (backend, agent_id.0.to_string())
}

/// Run one turn on `session` to its end.
async fn assert_serves_a_turn(backend: &AcpBackend, session: &SessionId) {
    let mut stream = backend
        .prompt(session, vec![])
        .await
        .expect("the adapter must still take a prompt for its other session");
    let mut last = None;
    while let Some(update) = stream.next().await {
        last = Some(update);
    }
    assert!(
        matches!(last, Some(Ok(Update::Done { .. }))),
        "the other session's turn must complete, got {last:?}"
    );
}

/// Release `session` while something that is not a turn on the wire
/// holds its turn lock and goes on holding it, and assert what the
/// release owes meanwhile: it returns at the cancel grace with the entry
/// gone and no `session/close` sent, and `sibling` is still served.
async fn release_while_the_turn_lock_stays_held(
    backend: &AcpBackend,
    rec: &Recorder,
    session: &SessionId,
    sibling: &SessionId,
    grace: Duration,
) {
    // With the clock paused, time advances only once every task is idle:
    // release waits on the pending close until the grace is spent.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(grace * 10, backend.release_session_checked(session))
        .await
        .expect("a turn lock that stays held must not hang release");
    let waited = started.elapsed();
    tokio::time::resume();

    assert_eq!(result, Ok(BackendCleanupDispositionV1::Complete));
    assert!(
        (grace..grace * 2).contains(&waited),
        "release waited {waited:?} on the pending close; it must wait out \
             the {grace:?} cancel grace and no longer"
    );
    assert!(backend.sessions.lock().await.get(session).is_none());
    settle_recording_agent(backend).await;
    assert!(
        rec.closes.lock().await.is_empty(),
        "session/close must not be sent underneath a held turn lock"
    );
    assert_serves_a_turn(backend, sibling).await;
}

/// What must hold once the holder of a released session's turn lock has
/// let go, however long after the cancel grace that was: the session is
/// closed exactly once, after its cancel, and `sibling` is still served.
async fn assert_closed_once_the_turn_lock_is_free(
    backend: &AcpBackend,
    rec: &Recorder,
    agent_id: &str,
    sibling: &SessionId,
) {
    closes_recorded(rec, 1).await;
    settle_recording_agent(backend).await;
    assert_eq!(
        *rec.teardown_log.lock().await,
        vec![format!("cancel:{agent_id}"), format!("close:{agent_id}")],
        "the close left pending at the grace goes out once, when the turn lock is free"
    );
    assert!(
        !backend.unavailable.load(Ordering::SeqCst),
        "closing one session must not fence the connection the others share"
    );
    assert_serves_a_turn(backend, sibling).await;
}

#[tokio::test]
async fn release_closes_a_session_whose_finished_turn_outlasts_the_grace() {
    let grace = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-FINISHING");
    let session = bkey("bridge-CLOSE-FINISHING");
    let sibling = bkey("bridge-CLOSE-FINISHING-SIBLING");
    let (backend, agent_id) =
        connect_closing_beside_a_sibling(&rec, grace, &session, &sibling).await;
    // The turn's result is terminal and its route is gone, so release's
    // cancel finds no turn to watch and nothing will ever escalate. The
    // driver is still persisting the outcome, under the turn lock.
    let (prompt, resume) = prompt_parked_at_record(&backend, &session, 8).await;
    let entry = backend.session_entry(&session).await.unwrap();
    assert!(!backend
        .updates()
        .unwrap()
        .lock()
        .unwrap()
        .contains_key(&AgentSessionId::new(agent_id.clone())));
    assert!(entry.turn_lock.try_lock().is_err());

    release_while_the_turn_lock_stays_held(&backend, &rec, &session, &sibling, grace).await;

    resume.notify_one();
    let mut stream = prompt
        .await
        .unwrap()
        .expect("the turn was on the wire before its session was released");
    while stream.next().await.is_some() {}
    assert_closed_once_the_turn_lock_is_free(&backend, &rec, &agent_id, &sibling).await;
}

#[tokio::test]
async fn release_closes_a_session_whose_unadmitted_prompt_outlasts_the_grace() {
    let grace = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-UNADMITTED");
    let session = bkey("bridge-CLOSE-UNADMITTED");
    let sibling = bkey("bridge-CLOSE-UNADMITTED-SIBLING");
    let (backend, agent_id) =
        connect_closing_beside_a_sibling(&rec, grace, &session, &sibling).await;
    // The prompt owns the turn lock and has installed nothing for its turn.
    let (prompt, resume) = prompt_parked_at_record(&backend, &session, 5).await;

    release_while_the_turn_lock_stays_held(&backend, &rec, &session, &sibling, grace).await;

    resume.notify_one();
    assert_refused_as_released(prompt).await;
    assert_closed_once_the_turn_lock_is_free(&backend, &rec, &agent_id, &sibling).await;
    assert_eq!(
        rec.prompt_log.lock().await.as_slice(),
        &["start", "end", "start", "end"],
        "only the sibling's two turns reach the agent"
    );
}

#[tokio::test]
async fn release_closes_a_session_whose_config_reconcile_outlasts_the_grace() {
    let grace = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-RECONCILING");
    let session = bkey("bridge-CLOSE-RECONCILING");
    let sibling = bkey("bridge-CLOSE-RECONCILING-SIBLING");
    let (backend, agent_id) =
        connect_closing_beside_a_sibling(&rec, grace, &session, &sibling).await;
    // A warm reconcile holds the turn lock across a
    // `session/set_config_option` that the agent is slow to answer.
    rec.gate_set_config.store(true, Ordering::SeqCst);
    let reconcile = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move {
            let spec = SessionSpec::from_config(EffectiveConfig {
                model: None,
                effort: Some(Effort::High),
                mode: None,
            });
            backend.reconcile_config(&session, &spec).await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while rec.set_config_options.lock().await.is_empty() {
            rec.set_config_seen.notified().await;
        }
    })
    .await
    .expect("the reconcile must reach the agent");

    release_while_the_turn_lock_stays_held(&backend, &rec, &session, &sibling, grace).await;

    rec.set_config_gate.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), reconcile)
            .await
            .expect("the reconcile settles once the agent answers")
            .unwrap(),
        Ok(bridge_core::orch::ReconcileOutcome::Applied)
    );
    assert_closed_once_the_turn_lock_is_free(&backend, &rec, &agent_id, &sibling).await;
}

/// Start a prompt for `session` and park it where it has just resolved
/// the key to its entry and has done nothing with that entry yet. Returns
/// the prompt with what resumes it. The hook blocks the worker it runs
/// on, so the caller needs a multi-threaded runtime.
fn prompt_parked_after_entry_lookup(
    backend: &Arc<AcpBackend>,
    session: &SessionId,
) -> (Prompt, Arc<std::sync::Barrier>) {
    let entered = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *backend.prompt_entry_hook.lock().unwrap() = Some(Arc::new({
        let entered = Arc::clone(&entered);
        let resume = Arc::clone(&resume);
        move || {
            entered.wait();
            resume.wait();
        }
    }));
    let prompt = {
        let backend = Arc::clone(backend);
        let session = session.clone();
        tokio::spawn(async move { backend.prompt(&session, vec![]).await })
    };
    entered.wait();
    // Only this prompt parks; a later one in the same test runs through.
    *backend.prompt_entry_hook.lock().unwrap() = None;
    (prompt, resume)
}

/// Every agent session id the recording agent has minted, in mint order.
/// Needs `Recorder::unique_minted_ids`.
fn minted_ids(rec: &Recorder) -> Vec<String> {
    (1..=rec.new_session_calls.load(Ordering::SeqCst))
        .map(|sequence| format!("{}-{sequence}", rec.minted_id))
        .collect()
}

/// What must hold once a caller that was parked on its entry while
/// `session` was released has settled, where the agent had minted
/// `minted` sessions by the time the caller parked.
async fn assert_parked_caller_left_nothing_behind(
    backend: &AcpBackend,
    rec: &Recorder,
    session: &SessionId,
    minted: usize,
) {
    settle_recording_agent(backend).await;
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        minted,
        "a caller whose entry was released must not send session/new"
    );
    assert!(
        rec.prompt_log.lock().await.is_empty(),
        "a caller whose entry was released must not send session/prompt"
    );
    assert!(
        backend.sessions.lock().await.get(session).is_none(),
        "a caller whose entry was released must not put a replacement entry in the map"
    );
    assert_eq!(
        *rec.closes.lock().await,
        minted_ids(rec),
        "no agent session may be left that a release did not close"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_parked_on_an_unminted_entry_does_not_mint_after_its_release() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-PARKED-UNMINTED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let control_id =
        release_control_session(&backend, "bridge-CLOSE-PARKED-UNMINTED-CONTROL").await;
    let session = bkey("bridge-CLOSE-PARKED-UNMINTED");
    // The prompt holds a fresh entry for the key and has minted nothing.
    let (prompt, resume) = prompt_parked_after_entry_lookup(&backend, &session);
    assert!(backend.sessions.lock().await.contains_key(&session));

    // Release runs to its end over that entry, which has nothing to close.
    assert_eq!(
        backend.release_session_checked(&session).await,
        Ok(BackendCleanupDispositionV1::Complete)
    );
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec![control_id]);

    resume.wait();
    let error = tokio::time::timeout(Duration::from_secs(2), prompt)
        .await
        .expect("a prompt that lost its entry to release must settle")
        .unwrap()
        .err()
        .expect("a prompt must not mint for an entry that was released under it");
    assert_eq!(error, BridgeError::InvalidStateTransition);
    assert_parked_caller_left_nothing_behind(&backend, &rec, &session, 1).await;

    // The key is free: the next call mints a fresh session for it.
    backend.ensure_session(&session).await.unwrap();
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_parked_on_a_minted_entry_does_not_remint_after_its_release() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-PARKED-MINTED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let session = bkey("bridge-CLOSE-PARKED-MINTED");
    let agent_id = backend.ensure_session(&session).await.unwrap();
    let agent_id = agent_id.0.to_string();
    // The prompt holds the minted entry and has not yet asked it for its
    // agent session.
    let (prompt, resume) = prompt_parked_after_entry_lookup(&backend, &session);

    // Release runs to its end: cancel, removal, and the close.
    assert_eq!(
        backend.release_session_checked(&session).await,
        Ok(BackendCleanupDispositionV1::Complete)
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.teardown_log.lock().await,
        vec![format!("cancel:{agent_id}"), format!("close:{agent_id}")]
    );

    resume.wait();
    assert_refused_as_released(prompt).await;
    assert_parked_caller_left_nothing_behind(&backend, &rec, &session, 1).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![agent_id],
        "the released session is closed exactly once"
    );
}

#[tokio::test]
async fn reconcile_parked_on_an_unminted_entry_does_not_mint_after_its_release() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-PARKED-RECONCILE");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = Arc::new(connect_recording(rec.clone()).await);
    let control_id =
        release_control_session(&backend, "bridge-CLOSE-PARKED-RECONCILE-CONTROL").await;
    let session = bkey("bridge-CLOSE-PARKED-RECONCILE");
    // An unminted entry whose single-flight lock the test owns, so that a
    // reconcile minting through this entry parks before it decides to.
    let entry = backend.session_entry(&session).await.unwrap();
    let minting = Arc::clone(&entry.init_lock).lock_owned().await;

    // Reconcile, then release, queue on the session map in that order. The
    // map is granted first come, first served: reconcile resolves the key
    // to the entry above, and release unpublishes that entry before
    // reconcile could get back to the map.
    let parked = backend.sessions.lock().await;
    let reconcile = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move {
            backend
                .reconcile_config(&session, &SessionSpec::from_config(Default::default()))
                .await
        })
    };
    tokio::task::yield_now().await;
    let release = spawn_release(&backend, &session);
    tokio::task::yield_now().await;
    drop(parked);
    unpublished(&backend, &session).await;
    assert!(!reconcile.is_finished());

    // Release is waiting for the mint the test poses as. Let both go on.
    drop(minting);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), release)
            .await
            .expect("release ends once the entry's single-flight lock is free")
            .unwrap(),
        Ok(BackendCleanupDispositionV1::Complete)
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), reconcile)
            .await
            .expect("a reconcile that lost its entry to release must settle")
            .unwrap(),
        Err(BridgeError::InvalidStateTransition),
        "a reconcile must not mint for an entry that was released under it"
    );
    assert_parked_caller_left_nothing_behind(&backend, &rec, &session, 1).await;
    assert_eq!(*rec.closes.lock().await, vec![control_id]);
}

#[tokio::test]
async fn close_flight_reports_a_typed_outcome_per_agent_session() {
    // Long enough that an answer always arrives first; short where the
    // case under test is an answer that never comes.
    let answered = Duration::from_secs(5);
    let expires = Duration::from_millis(50);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-OUTCOME");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let owner_key_fingerprint = CLOSE_FINGERPRINT;
    // Deadlines are reached by the idle runtime advancing the clock.
    tokio::time::pause();

    let acknowledged = bkey("bridge-CLOSE-OUTCOME-ACKNOWLEDGED");
    let acknowledged_id = backend.ensure_session(&acknowledged).await.unwrap();
    assert_eq!(
        close_flight_outcomes(&backend, &acknowledged, answered).await,
        [AcpTraceEvent::SessionCloseAcknowledged {
            owner_key_fingerprint
        }]
    );

    let rejected = bkey("bridge-CLOSE-OUTCOME-REJECTED");
    let rejected_id = backend.ensure_session(&rejected).await.unwrap();
    rec.reject_close.store(true, Ordering::SeqCst);
    assert_eq!(
        close_flight_outcomes(&backend, &rejected, answered).await,
        [AcpTraceEvent::SessionCloseRejected {
            owner_key_fingerprint,
            rpc_code: -32603,
        }]
    );
    rec.reject_close.store(false, Ordering::SeqCst);

    let unanswered = bkey("bridge-CLOSE-OUTCOME-UNANSWERED");
    let unanswered_id = backend.ensure_session(&unanswered).await.unwrap();
    rec.hang_close.store(true, Ordering::SeqCst);
    assert_eq!(
        close_flight_outcomes(&backend, &unanswered, expires).await,
        [AcpTraceEvent::SessionCloseUnanswered {
            owner_key_fingerprint
        }]
    );

    // On the wire, then the connection is retired before any answer:
    // the missing answer is the bridge's own teardown, not the agent's.
    let retired = bkey("bridge-CLOSE-OUTCOME-RETIRED");
    let retired_id = backend.ensure_session(&retired).await.unwrap();
    let fenced = bkey("bridge-CLOSE-OUTCOME-FENCED");
    backend.ensure_session(&fenced).await.unwrap();
    let (dispatched, dispatch_settled) = oneshot::channel();
    let (outcomes, ()) = tokio::join!(
        close_flight(&backend, &retired, expires, dispatched),
        async {
            dispatch_settled.await.expect("the flight dispatches");
            backend.retire().await.unwrap();
        }
    );
    assert_eq!(
        outcomes,
        [AcpTraceEvent::SessionCloseAbandoned {
            owner_key_fingerprint,
            sent: true,
            connection_unavailable: true,
        }]
    );

    // Already fenced: nothing is sent at all.
    assert_eq!(
        close_flight_outcomes(&backend, &fenced, answered).await,
        [AcpTraceEvent::SessionCloseAbandoned {
            owner_key_fingerprint,
            sent: false,
            connection_unavailable: true,
        }]
    );

    tokio::time::resume();
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        [acknowledged_id, rejected_id, unanswered_id, retired_id].map(|id| id.0.to_string()),
        "an unsent close never reaches the agent"
    );
}

#[tokio::test]
async fn close_flight_gives_up_on_a_mint_that_outlives_the_deadline() {
    let expires = Duration::from_millis(50);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-UNSETTLED-MINT");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-UNSETTLED-MINT");
    let entry = backend.session_entry(&session).await.unwrap();
    // A mint in flight: it owns the single-flight lock and has an id from
    // `session/new` that it has neither published nor abandoned.
    let minting = Arc::clone(&entry.init_lock).lock_owned().await;
    let minted = AbandonedMintGuard::arm(
        Arc::clone(&entry),
        AgentSessionId::new("agent-sess-CLOSE-UNSETTLED-MINT"),
    );

    tokio::time::pause();
    let outcomes = close_flight_outcomes(&backend, &session, expires).await;
    tokio::time::resume();
    assert_eq!(
        outcomes,
        [AcpTraceEvent::SessionCloseAbandoned {
            owner_key_fingerprint: CLOSE_FINGERPRINT,
            sent: false,
            connection_unavailable: false,
        }],
        "the flight records that it gave up on the mint"
    );

    // The flight is gone. The mint can no longer publish, and it closes
    // what it minted itself when it settles.
    entry
        .publish_minted(
            AgentSessionId::new("agent-sess-CLOSE-UNSETTLED-MINT"),
            "/tmp".to_string(),
        )
        .expect_err("a released entry never gains an agent session");
    assert!(entry.agent_id.get().is_none());
    assert!(entry.minted_cwd.get().is_none());
    drop(minted);
    drop(minting);
    closes_recorded(&rec, 1).await;
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["agent-sess-CLOSE-UNSETTLED-MINT"]
    );
}

#[tokio::test]
async fn close_flight_closes_its_whole_backlog_after_the_caller_has_returned() {
    let grace = Duration::from_millis(100);
    let dispatch_delay = Duration::from_millis(40);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-BACKLOG");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-BACKLOG");
    let entry = backend.session_entry(&session).await.unwrap();
    // Four failed mints, one of them reported twice.
    for abandoned in ["first", "first", "second", "third", "fourth"] {
        entry.abandon_minted(AgentSessionId::new(abandoned));
    }

    // Each request is 40 ms after the last: two fit inside the grace, and
    // getting through all four takes 160 ms.
    tokio::time::pause();
    let (entry, closer) =
        unpublish_for_close(&backend, &session, grace, Some(dispatch_delay)).await;
    let started = tokio::time::Instant::now();
    let flight = closer.fly_released(entry, started + grace).await;
    let waited = started.elapsed();
    assert!(
        (grace..grace + dispatch_delay / 2).contains(&waited),
        "release waited {waited:?} on dispatch; the {grace:?} cancel grace \
             bounds its wait however long the backlog is"
    );
    assert!(
        !flight.is_finished(),
        "the flight works through the rest of the backlog on its own"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["first", "second"],
        "the caller returned at its deadline with half the backlog still to send"
    );
    let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
        .await
        .expect("a close flight must end once it is through its backlog")
        .unwrap();
    tokio::time::resume();

    let acknowledged = AcpTraceEvent::SessionCloseAcknowledged {
        owner_key_fingerprint: CLOSE_FINGERPRINT,
    };
    assert_eq!(
        outcomes, [acknowledged; 4],
        "one outcome per distinct agent session, closed and answered \
             whichever side of the caller's deadline it was sent on"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["first", "second", "third", "fourth"],
        "the deadline leaves no id unsent, and no id is sent twice"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn close_flight_yields_to_the_runtime_between_batches_of_its_backlog() {
    let grace = Duration::from_millis(100);
    // Long enough that every answer arrives first.
    let answered = Duration::from_secs(5);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-YIELDING");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-YIELDING");
    let entry = backend.session_entry(&session).await.unwrap();
    // Several batches of failed mints, the first of them reported twice.
    let backlog: Vec<String> = (0..CLOSE_BATCH * 6)
        .map(|mint| format!("abandoned-{mint}"))
        .collect();
    for abandoned in backlog.iter().chain(backlog.first()) {
        entry.abandon_minted(AgentSessionId::new(abandoned.clone()));
    }

    // This runtime has one thread and nothing delays a request, so the
    // flight's own yields are all that lets another task run before the
    // backlog is through. The clock is paused: only the witness moves it.
    tokio::time::pause();
    let (entry, closer) = unpublish_for_close(&backend, &session, answered, None).await;
    let sent = Arc::clone(&closer.sent);
    // Another task on the flight's runtime. It reports how much of the
    // backlog was on the wire when it first ran with the flight under
    // way, and at that point takes the clock past the caller's deadline,
    // by the millisecond that timers resolve to.
    let witness = tokio::spawn({
        let sent = Arc::clone(&sent);
        async move {
            loop {
                let sent = sent.load(Ordering::SeqCst);
                if sent > 0 {
                    tokio::time::advance(grace + Duration::from_millis(1)).await;
                    return sent;
                }
                tokio::task::yield_now().await;
            }
        }
    });
    let started = tokio::time::Instant::now();
    let flight = closer.fly_released(entry, started + grace).await;
    let waited = started.elapsed();
    let sent_on_return = sent.load(Ordering::SeqCst);
    let flying_on_return = !flight.is_finished();

    let witnessed = witness.await.unwrap();
    assert!(
        (1..backlog.len()).contains(&witnessed),
        "another task first ran with {witnessed} of {} closes sent; the \
             flight must yield to the runtime between batches of its backlog",
        backlog.len()
    );
    assert!(
        (grace..grace * 2).contains(&waited),
        "release waited {waited:?} on dispatch; the {grace:?} cancel grace \
             bounds its wait however long the backlog is"
    );
    assert!(
        flying_on_return && sent_on_return < backlog.len(),
        "the flight works through the rest of the backlog on its own; \
             {sent_on_return} of {} closes were sent when release returned",
        backlog.len()
    );
    let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
        .await
        .expect("a close flight must end once it is through its backlog")
        .unwrap();
    tokio::time::resume();

    let acknowledged = AcpTraceEvent::SessionCloseAcknowledged {
        owner_key_fingerprint: CLOSE_FINGERPRINT,
    };
    assert_eq!(
        outcomes,
        vec![acknowledged; backlog.len()],
        "one outcome per distinct agent session"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        backlog,
        "yielding leaves no id unsent, and no id is sent twice"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn close_flight_yields_to_the_runtime_between_batches_of_its_outcomes() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-SETTLING-BACKLOG");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-SETTLING-BACKLOG");
    let entry = backend.session_entry(&session).await.unwrap();
    let backlog = CLOSE_BATCH * 6;
    for mint in 0..backlog {
        entry.abandon_minted(AgentSessionId::new(format!("abandoned-{mint}")));
    }
    // On a fenced connection every close comes back unsent. No outcome
    // has an answer to wait for, so the flight's own yields are all that
    // comes between one and the next.
    backend.retire().await.unwrap();

    let (entry, closer) = unpublish_for_close(&backend, &session, DEFAULT_CANCEL_GRACE, None).await;
    let (dispatched, mut dispatch_settled) = oneshot::channel();
    let deadline = tokio::time::Instant::now() + DEFAULT_CANCEL_GRACE;
    let flight = tokio::spawn(closer.close_released(entry, deadline, dispatched));
    tokio::time::timeout(Duration::from_secs(2), async {
        while dispatch_settled.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a fenced flight has nothing to wait for before it signals dispatch");
    assert!(
        !flight.is_finished(),
        "the flight must signal dispatch, which lets the release caller \
             go, without first settling its whole backlog in one poll"
    );

    let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
        .await
        .expect("a close flight must end once it is through its backlog")
        .unwrap();
    let unsent = AcpTraceEvent::SessionCloseAbandoned {
        owner_key_fingerprint: CLOSE_FINGERPRINT,
        sent: false,
        connection_unavailable: true,
    };
    assert_eq!(
        outcomes,
        vec![unsent; backlog],
        "one outcome per distinct agent session"
    );
    settle_recording_agent(&backend).await;
    assert!(
        rec.closes.lock().await.is_empty(),
        "nothing is sent on a fenced connection"
    );
}

#[tokio::test]
async fn close_flight_does_not_hold_abandoned_ids_behind_the_turn_lock() {
    let rec = Recorder::advertising_close("agent-sess-CLOSE-TURNLESS");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-TURNLESS");
    let published = backend.ensure_session(&session).await.unwrap();
    let entry = backend.session_entry(&session).await.unwrap();
    // Something is still acting on the published session, one id was
    // abandoned before release, and a mint in flight holds another. The
    // entry is put together by hand: the flight must keep the three apart
    // whatever combination it is handed.
    let turn = Arc::clone(&entry.turn_lock).lock_owned().await;
    entry.abandon_minted(AgentSessionId::new("abandoned-before"));
    let minting = Arc::clone(&entry.init_lock).lock_owned().await;
    let minted =
        AbandonedMintGuard::arm(Arc::clone(&entry), AgentSessionId::new("abandoned-during"));

    let (entry, closer) = unpublish_for_close(&backend, &session, DEFAULT_CANCEL_GRACE, None).await;
    let (dispatched, mut dispatch_settled) = oneshot::channel();
    let deadline = tokio::time::Instant::now() + DEFAULT_CANCEL_GRACE;
    let flight = tokio::spawn(closer.close_released(entry, deadline, dispatched));
    closes_recorded(&rec, 1).await;
    // The mint settles while the flight is waiting for it.
    drop(minted);
    drop(minting);
    closes_recorded(&rec, 2).await;
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["abandoned-before", "abandoned-during"],
        "ids that never carried a turn are closed while the turn lock is held"
    );
    assert!(
        dispatch_settled.try_recv().is_err() && !flight.is_finished(),
        "only the published id waits for the turn lock"
    );

    drop(turn);
    let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
        .await
        .expect("the flight ends once the turn lock is free")
        .unwrap();
    let acknowledged = AcpTraceEvent::SessionCloseAcknowledged {
        owner_key_fingerprint: CLOSE_FINGERPRINT,
    };
    assert_eq!(outcomes, [acknowledged; 3]);
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["abandoned-before", "abandoned-during", published.0.as_ref()]
    );
}

#[tokio::test]
async fn close_flight_settles_sent_closes_while_the_published_id_waits_for_the_turn_lock() {
    let grace = Duration::from_millis(50);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-SETTLING");
    rec.hang_close.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-CLOSE-SETTLING");
    backend.ensure_session(&session).await.unwrap();
    let entry = backend.session_entry(&session).await.unwrap();
    // One id that never carried a turn, whose close the agent will not
    // answer, beside a published id whose turn lock stays held.
    entry.abandon_minted(AgentSessionId::new("abandoned"));
    let turn = Arc::clone(&entry.turn_lock).lock_owned().await;

    // Deadlines are reached by the idle runtime advancing the clock.
    tokio::time::pause();
    let (entry, closer) = unpublish_for_close(&backend, &session, grace, None).await;
    let (dispatched, _dispatch_settled) = oneshot::channel();
    let deadline = tokio::time::Instant::now() + grace;
    let flight = tokio::spawn(closer.close_released(entry, deadline, dispatched));
    // The abandoned id's close runs out of grace while the flight is
    // still waiting for the turn lock. Its outcome is settled then, so a
    // fence that closes afterwards cannot pass it off as the bridge's own
    // teardown.
    tokio::time::sleep(grace * 4).await;
    backend.retire().await.unwrap();
    drop(turn);
    let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
        .await
        .expect("the flight ends once the turn lock is free")
        .unwrap();
    tokio::time::resume();

    let owner_key_fingerprint = CLOSE_FINGERPRINT;
    assert_eq!(
        outcomes,
        [
            AcpTraceEvent::SessionCloseUnanswered {
                owner_key_fingerprint
            },
            AcpTraceEvent::SessionCloseAbandoned {
                owner_key_fingerprint,
                sent: false,
                connection_unavailable: true,
            },
        ],
        "a close already sent is answered or not within its own grace, \
             whatever the published id is still waiting for"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec!["abandoned"]);
}

#[tokio::test]
async fn close_pending_behind_a_held_turn_lock_ends_when_the_connection_is_fenced() {
    let grace = Duration::from_millis(50);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-PENDING-FENCED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    // While the connection is usable, release closes.
    let control_id = release_control_session(&backend, "bridge-CLOSE-PENDING-FENCED-CONTROL").await;
    let session = bkey("bridge-CLOSE-PENDING-FENCED");
    backend.ensure_session(&session).await.unwrap();
    let turn = Arc::clone(&backend.session_entry(&session).await.unwrap().turn_lock)
        .lock_owned()
        .await;

    // Deadlines are reached by the idle runtime advancing the clock.
    tokio::time::pause();
    let (entry, closer) = unpublish_for_close(&backend, &session, grace, None).await;
    let started = tokio::time::Instant::now();
    let flight = closer.fly_released(entry, started + grace).await;
    let waited = started.elapsed();
    assert!(
        (grace..grace * 2).contains(&waited),
        "release waited {waited:?} on the pending close; the {grace:?} \
             cancel grace bounds its wait"
    );
    tokio::time::sleep(grace * 4).await;
    assert!(
        !flight.is_finished(),
        "the close stays owed past the deadline while the turn lock is held"
    );

    // The fence is the one thing that ends a close still owed.
    backend.retire().await.unwrap();
    drop(turn);
    let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
        .await
        .expect("the flight ends once the turn lock is free")
        .unwrap();
    tokio::time::resume();

    assert_eq!(
        outcomes,
        [AcpTraceEvent::SessionCloseAbandoned {
            owner_key_fingerprint: CLOSE_FINGERPRINT,
            sent: false,
            connection_unavailable: true,
        }]
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec![control_id],
        "nothing is sent on a connection fenced while the close was pending"
    );
}

#[tokio::test]
async fn close_sent_after_the_release_deadline_has_its_own_grace_to_be_answered() {
    /// Run a close flight for `session` whose close can only go out well
    /// after the flight's deadline. Returns its outcomes with how long it
    /// took to settle them once the close was free to go.
    async fn close_late_behind_the_turn_lock(
        backend: &AcpBackend,
        session: &SessionId,
        grace: Duration,
    ) -> (Vec<AcpTraceEvent>, Duration) {
        let turn = Arc::clone(&backend.session_entry(session).await.unwrap().turn_lock)
            .lock_owned()
            .await;
        let (entry, closer) = unpublish_for_close(backend, session, grace, None).await;
        let deadline = tokio::time::Instant::now() + grace;
        let flight = closer.fly_released(entry, deadline).await;
        tokio::time::sleep(grace * 4).await;
        drop(turn);
        let freed = tokio::time::Instant::now();
        let outcomes = tokio::time::timeout(Duration::from_secs(5), flight)
            .await
            .expect("the flight ends once its close is answered or its grace is spent")
            .unwrap();
        (outcomes, freed.elapsed())
    }

    let grace = Duration::from_millis(50);
    let rec = Recorder::advertising_close("agent-sess-CLOSE-LATE-ANSWER");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let backend = connect_recording(rec.clone()).await;
    let owner_key_fingerprint = CLOSE_FINGERPRINT;
    let answered = bkey("bridge-CLOSE-LATE-ANSWERED");
    let answered_id = backend.ensure_session(&answered).await.unwrap();
    let unanswered = bkey("bridge-CLOSE-LATE-UNANSWERED");
    let unanswered_id = backend.ensure_session(&unanswered).await.unwrap();
    // Deadlines are reached by the idle runtime advancing the clock.
    tokio::time::pause();

    let (outcomes, settled_in) = close_late_behind_the_turn_lock(&backend, &answered, grace).await;
    assert_eq!(
        outcomes,
        [AcpTraceEvent::SessionCloseAcknowledged {
            owner_key_fingerprint
        }],
        "an answer is awaited from when its close was sent, not from a \
             release deadline that had already passed by then"
    );
    assert!(
        settled_in < grace,
        "an answered close settled only after {settled_in:?}"
    );

    rec.hang_close.store(true, Ordering::SeqCst);
    let (outcomes, settled_in) =
        close_late_behind_the_turn_lock(&backend, &unanswered, grace).await;
    assert_eq!(
        outcomes,
        [AcpTraceEvent::SessionCloseUnanswered {
            owner_key_fingerprint
        }]
    );
    assert!(
        (grace..grace * 2).contains(&settled_in),
        "an unanswered close was waited on for {settled_in:?}; its answer \
             is given one {grace:?} grace from when it was sent"
    );

    tokio::time::resume();
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        [answered_id, unanswered_id].map(|id| id.0.to_string())
    );
}

#[tokio::test]
async fn observed_release_records_teardown_and_removes_session_state() {
    let rec = Recorder::new("agent-sess-RELEASE-OBSERVED");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-RELEASE-OBSERVED");
    backend
        .configure_session(&session, &SessionSpec::from_config(Default::default()))
        .await
        .unwrap();
    backend.ensure_session(&session).await.unwrap();
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

    backend
        .release_session_observed(&session, observer.clone())
        .await
        .unwrap();

    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .all(|event| { event.transition().phase() == DiagnosticPhase::Teardown }));
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
    assert!(backend.sessions.lock().await.get(&session).is_none());
    assert!(backend.session_cfg.lock().unwrap().get(&session).is_none());
    tokio::time::timeout(Duration::from_secs(2), rec.cancel_seen.notified())
        .await
        .expect("observed release must dispatch session/cancel");
}

#[tokio::test]
async fn checked_release_keeps_shared_ro_process_for_another_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_attempt = Arc::clone(&calls);
    let process_unavailable = Arc::new(AtomicBool::new(false));
    let unavailable_for_attempt = Arc::clone(&process_unavailable);
    let attempt: ReapAttemptFn = Arc::new(move |_runtime, _name| {
        let calls = Arc::clone(&calls_for_attempt);
        let unavailable = Arc::clone(&unavailable_for_attempt);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            unavailable.store(true, Ordering::SeqCst);
            Ok(())
        })
    });
    let controller = ReapController::new("docker", "a2a-ro-shared-checked", attempt);
    let recorder = Recorder::new("agent-sess-RO-SHARED-CHECKED");
    recorder.unique_minted_ids.store(true, Ordering::SeqCst);
    let mut backend = connect_recording(recorder).await;
    backend.container_reap = Some(controller.clone());
    backend.unavailable = Arc::clone(&process_unavailable);
    let first = bkey("bridge-RO-SHARED-CHECKED-1");
    let second = bkey("bridge-RO-SHARED-CHECKED-2");
    backend.ensure_session(&first).await.unwrap();

    backend.release_session_checked(&first).await.unwrap();
    let reaps_after_session_release = calls.load(Ordering::SeqCst);

    let mut stream = backend.prompt(&second, vec![]).await.unwrap();
    while stream.next().await.is_some() {}
    backend.retire().await.unwrap();
    controller.reap_observed().await.unwrap();

    assert_eq!(
        reaps_after_session_release, 0,
        "per-session release must not reap the process shared by another session"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn observed_release_keeps_shared_ro_process_during_another_session_prompt() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_attempt = Arc::clone(&calls);
    let process_unavailable = Arc::new(AtomicBool::new(false));
    let unavailable_for_attempt = Arc::clone(&process_unavailable);
    let attempt: ReapAttemptFn = Arc::new(move |_runtime, _name| {
        let calls = Arc::clone(&calls_for_attempt);
        let unavailable = Arc::clone(&unavailable_for_attempt);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            unavailable.store(true, Ordering::SeqCst);
            Ok(())
        })
    });
    let controller = ReapController::new("docker", "a2a-ro-shared-observed", attempt);
    let recorder = Recorder::new("agent-sess-RO-SHARED-OBSERVED");
    recorder.unique_minted_ids.store(true, Ordering::SeqCst);
    recorder.gate_prompt.store(true, Ordering::SeqCst);
    let mut backend = connect_recording(recorder.clone()).await;
    backend.container_reap = Some(controller.clone());
    backend.unavailable = Arc::clone(&process_unavailable);
    let backend = Arc::new(backend);
    let first = bkey("bridge-RO-SHARED-OBSERVED-1");
    let second = bkey("bridge-RO-SHARED-OBSERVED-2");
    backend.ensure_session(&first).await.unwrap();
    backend.ensure_session(&second).await.unwrap();

    let mut stream = backend.prompt(&second, vec![]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), recorder.prompt_started.notified())
        .await
        .expect("the second session prompt must be active before releasing the first");
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    backend
        .release_session_observed(&first, observer)
        .await
        .unwrap();
    let reaps_while_other_prompt_active = calls.load(Ordering::SeqCst);
    let unavailable_while_other_prompt_active = process_unavailable.load(Ordering::SeqCst);

    recorder.prompt_gate.notify_one();
    while stream.next().await.is_some() {}
    backend.retire().await.unwrap();
    controller.reap_observed().await.unwrap();

    assert_eq!(
        reaps_while_other_prompt_active, 0,
        "releasing one session must not reap a shared process with accepted work in another"
    );
    assert!(
        !unavailable_while_other_prompt_active,
        "releasing one session must leave the shared connection usable"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn observed_ro_session_release_defers_one_container_reap_until_retirement() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_attempt = Arc::clone(&calls);
    let attempt: ReapAttemptFn = Arc::new(move |_runtime, _name| {
        let calls = Arc::clone(&calls_for_attempt);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    });
    let controller = ReapController::new("docker", "a2a-ro-release-success", attempt);
    let config = test_config();
    let recorder = Recorder::new("agent-sess-RO-RELEASE-SUCCESS");
    let mut backend = connect_recording_with(recorder.clone(), config).await;
    backend.container_reap = Some(controller.clone());
    let session = bkey("bridge-RO-RELEASE-SUCCESS");
    backend.ensure_session(&session).await.unwrap();
    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

    backend
        .release_session_observed(&session, observer.clone())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(controller.result(), None);

    // Process-scoped retirement owns the one removal attempt.
    backend.retire().await.unwrap();
    controller.reap_observed().await.unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Completed);
    assert_eq!(
        events[1].transition().code().map(|code| code.as_str()),
        Some("acp.teardown.released")
    );
    tokio::time::timeout(Duration::from_secs(2), recorder.cancel_seen.notified())
        .await
        .expect("observed :ro release still clears the ACP session");
}

#[tokio::test]
async fn observed_ro_session_release_defers_typed_runtime_failure_to_retirement() {
    for failure in [
        ReapFailure::Spawn,
        ReapFailure::Timeout,
        ReapFailure::NonZeroExit,
        ReapFailure::WorkerPanicked,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_attempt = Arc::clone(&calls);
        let attempt: ReapAttemptFn = Arc::new(move |_runtime, _name| {
            let calls = Arc::clone(&calls_for_attempt);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(failure)
            })
        });
        let controller = ReapController::new("docker", "a2a-ro-release-failure", attempt);
        let config = test_config();
        let mut backend =
            connect_recording_with(Recorder::new("agent-sess-RO-RELEASE-FAILURE"), config).await;
        backend.container_reap = Some(controller.clone());
        let session = bkey("bridge-RO-RELEASE-FAILURE");
        backend.ensure_session(&session).await.unwrap();
        let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

        backend
            .release_session_observed(&session, observer.clone())
            .await
            .expect("per-session release does not own process cleanup");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(controller.result(), None);
        let events = observer.snapshot().await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].transition().status(), PhaseStatus::Started);
        assert_eq!(events[1].transition().status(), PhaseStatus::Completed);

        backend.retire().await.unwrap();
        assert_eq!(controller.reap_observed().await, Err(failure));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn checked_ro_session_release_defers_typed_runtime_failure_to_retirement() {
    let attempt: ReapAttemptFn =
        Arc::new(|_runtime, _name| Box::pin(async move { Err(ReapFailure::Timeout) }));
    let controller = ReapController::new("docker", "a2a-ro-checked", attempt);
    let mut backend =
        connect_recording_with(Recorder::new("agent-sess-RO-CHECKED"), test_config()).await;
    backend.container_reap = Some(controller.clone());
    let session = bkey("bridge-RO-CHECKED");
    backend.ensure_session(&session).await.unwrap();

    backend.release_session_checked(&session).await.unwrap();
    assert_eq!(controller.result(), None);

    backend.retire().await.unwrap();
    assert_eq!(controller.reap_observed().await, Err(ReapFailure::Timeout));
    assert_eq!(controller.result(), Some(Err(ReapFailure::Timeout)));
}

#[tokio::test]
async fn checked_ro_session_release_does_not_wait_for_process_cleanup() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let attempt: ReapAttemptFn = {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        Arc::new(move |_runtime, _name| {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        })
    };
    let controller = ReapController::new("docker", "a2a-ro-checked-ok", attempt);
    let mut backend =
        connect_recording_with(Recorder::new("agent-sess-RO-CHECKED-OK"), test_config()).await;
    backend.container_reap = Some(controller.clone());
    let backend = Arc::new(backend);
    let session = bkey("bridge-RO-CHECKED-OK");
    backend.ensure_session(&session).await.unwrap();

    let task = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.release_session_checked(&session).await })
    };
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("checked session release must not wait for process cleanup")
        .unwrap()
        .unwrap();
    assert_eq!(controller.result(), None);

    backend.retire().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("retirement starts process cleanup");
    release.notify_one();
    controller.reap_observed().await.unwrap();
    assert_eq!(controller.result(), Some(Ok(())));
}

#[tokio::test]
async fn canceled_checked_ro_session_release_leaves_process_cleanup_for_retirement() {
    let entered = Arc::new(Notify::new());
    let attempt: ReapAttemptFn = {
        let entered = Arc::clone(&entered);
        Arc::new(move |_runtime, _name| {
            let entered = Arc::clone(&entered);
            Box::pin(async move {
                entered.notify_one();
                Ok(())
            })
        })
    };
    let controller = ReapController::new("docker", "a2a-ro-checked-cancel-safe", attempt);
    let mut backend = connect_recording_with(
        Recorder::new("agent-sess-RO-CHECKED-CANCEL-SAFE"),
        test_config(),
    )
    .await;
    backend.container_reap = Some(controller.clone());
    let backend = Arc::new(backend);
    let session = bkey("bridge-RO-CHECKED-CANCEL-SAFE");

    let sessions_guard = backend.sessions.lock().await;
    let release = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.release_session_checked(&session).await })
    };
    tokio::task::yield_now().await;
    release.abort();
    assert!(release.await.unwrap_err().is_cancelled());
    assert_eq!(controller.result(), None);
    drop(sessions_guard);

    backend.retire().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("retirement starts process cleanup");
    assert_eq!(controller.reap_observed().await, Ok(()));
}

#[tokio::test]
async fn canceled_observed_ro_session_release_leaves_process_cleanup_for_retirement() {
    let entered = Arc::new(Notify::new());
    let attempt: ReapAttemptFn = {
        let entered = Arc::clone(&entered);
        Arc::new(move |_runtime, _name| {
            let entered = Arc::clone(&entered);
            Box::pin(async move {
                entered.notify_one();
                Ok(())
            })
        })
    };
    let controller = ReapController::new("docker", "a2a-ro-observed-cancel-safe", attempt);
    let mut backend = connect_recording_with(
        Recorder::new("agent-sess-RO-OBSERVED-CANCEL-SAFE"),
        test_config(),
    )
    .await;
    backend.container_reap = Some(controller.clone());
    let backend = Arc::new(backend);
    let session = bkey("bridge-RO-OBSERVED-CANCEL-SAFE");

    let sessions_guard = backend.sessions.lock().await;
    let release = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
        tokio::spawn(async move { backend.release_session_observed(&session, observer).await })
    };
    tokio::task::yield_now().await;
    release.abort();
    assert!(release.await.unwrap_err().is_cancelled());
    assert_eq!(controller.result(), None);
    drop(sessions_guard);

    backend.retire().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("retirement starts process cleanup");
    assert_eq!(controller.reap_observed().await, Ok(()));
}

#[tokio::test]
async fn rejected_ro_session_release_observation_does_not_reap_shared_process() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_attempt = Arc::clone(&calls);
    let entered = Arc::new(Notify::new());
    let entered_for_attempt = Arc::clone(&entered);
    let release = Arc::new(Notify::new());
    let release_for_attempt = Arc::clone(&release);
    let attempt: ReapAttemptFn = Arc::new(move |_runtime, _name| {
        let calls = Arc::clone(&calls_for_attempt);
        let entered = Arc::clone(&entered_for_attempt);
        let release = Arc::clone(&release_for_attempt);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            entered.notify_one();
            release.notified().await;
            Ok(())
        })
    });
    let controller = ReapController::new("docker", "a2a-ro-release-rejected", attempt);
    let config = test_config();
    let mut backend =
        connect_recording_with(Recorder::new("agent-sess-RO-RELEASE-REJECTED"), config).await;
    backend.container_reap = Some(controller.clone());
    let backend = Arc::new(backend);
    let session = bkey("bridge-RO-RELEASE-REJECTED");
    backend.ensure_session(&session).await.unwrap();
    let rejecting = Arc::new(RejectOnRecord {
        count: AtomicU64::new(0),
        reject_at: 1,
    });
    let backend_for_release = Arc::clone(&backend);
    let session_for_release = session.clone();
    let task = tokio::spawn(async move {
        backend_for_release
            .release_session_observed(&session_for_release, rejecting)
            .await
    });

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the rejected diagnostic write must return promptly")
            .unwrap(),
        Err(BridgeError::StoreFailure)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(controller.result(), None);
    assert!(backend.sessions.lock().await.get(&session).is_some());

    backend.retire().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("retirement starts process cleanup");
    release.notify_one();
    assert_eq!(controller.reap_observed().await, Ok(()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_release_event_persistence_precedes_later_retirement_result() {
    let attempt: ReapAttemptFn =
        Arc::new(|_runtime, _name| Box::pin(async move { Err(ReapFailure::Timeout) }));
    let controller = ReapController::new("docker", "a2a-ro-persistence", attempt);
    let mut backend =
        connect_recording_with(Recorder::new("agent-sess-RO-PERSISTENCE"), test_config()).await;
    backend.container_reap = Some(controller.clone());
    let session = bkey("bridge-RO-PERSISTENCE");
    backend.ensure_session(&session).await.unwrap();
    let rejecting = Arc::new(RejectOnRecord {
        count: AtomicU64::new(0),
        reject_at: 2,
    });

    assert_eq!(
        backend.release_session_observed(&session, rejecting).await,
        Err(BridgeError::StoreFailure),
        "the failed-event journal write is a real persistence boundary"
    );
    assert_eq!(
        controller.result(),
        None,
        "per-session observation never starts process cleanup"
    );
    backend.retire().await.unwrap();
    assert_eq!(controller.reap_observed().await, Err(ReapFailure::Timeout));
    assert_eq!(controller.result(), Some(Err(ReapFailure::Timeout)));
}

#[tokio::test]
async fn observed_pre_dispatch_cancel_and_release_failures_are_not_accepted() {
    let backend = AcpBackend {
        opencode_adapter: false,
        conn: None,
        supervised: Arc::new(StdMutex::new(None)),
        stderr_ring: None,
        config: Some(test_config()),
        container_reap: None,
        reaped: Arc::new(AtomicBool::new(false)),
        unavailable: Arc::new(AtomicBool::new(false)),
        dispatch_gate: Arc::new(StdMutex::new(())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        session_catalogs: Arc::new(StdMutex::new(HashMap::new())),
        delivered_redaction_values: Arc::new(StdMutex::new(HashSet::new())),
        session_cfg: Arc::new(StdMutex::new(HashMap::new())),
        pending_turn_meta: StdMutex::new(HashMap::new()),
        pending_turn_liveness: StdMutex::new(HashMap::new()),
        prefix_attestation_capability: PrefixAttestationCapability::default(),
        terminal_evidence_capability: EvidenceCapability::Unsupported,
        policy: Arc::new(StdMutex::new(
            Arc::new(AutoApprovePolicy) as Arc<dyn PolicyEngine>
        )),
        permission_registry: Arc::new(StdMutex::new(None)),
        perm_timeout_ms: Arc::new(AtomicU64::new(120_000)),
        prompt_snapshot_hook: StdMutex::new(None),
        prompt_entry_hook: StdMutex::new(None),
        before_process_redactor_hook: StdMutex::new(None),
        fail_deferred_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_cancel_send: Arc::new(AtomicBool::new(false)),
        fail_process_owner_attach: Arc::new(AtomicBool::new(false)),
        fail_process_owner_detach: Arc::new(AtomicBool::new(false)),
    };
    let session = bkey("bridge-RELEASE-ERROR");
    backend
        .configure_session(&session, &SessionSpec::from_config(Default::default()))
        .await
        .unwrap();
    let _ = backend.session_entry(&session).await.unwrap();
    let cancel_observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
    let cancel_error = backend
        .cancel_observed(&session, cancel_observer.clone())
        .await
        .expect_err("missing ACP connection must fail observed cancellation");
    assert_agent_failure(
        &cancel_error,
        DiagnosticPhase::Teardown,
        DiagnosticFailureClass::Transport,
        false,
    );
    let cancel_events = cancel_observer.snapshot().await;
    assert_eq!(cancel_events.len(), 2);
    assert_eq!(cancel_events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(cancel_events[1].transition().status(), PhaseStatus::Failed);

    let checked_error = backend.release_session_checked(&session).await.expect_err(
        "checked release must not downgrade a transport failure to best-effort success",
    );
    assert!(matches!(checked_error, BridgeError::AgentCrashed { .. }));
    assert!(backend.sessions.lock().await.get(&session).is_none());
    assert!(backend.session_cfg.lock().unwrap().get(&session).is_none());

    backend
        .configure_session(&session, &SessionSpec::from_config(Default::default()))
        .await
        .unwrap();
    let _ = backend.session_entry(&session).await.unwrap();

    let observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

    let error = backend
        .release_session_observed(&session, observer.clone())
        .await
        .expect_err("missing ACP connection must be a teardown failure");
    assert_agent_failure(
        &error,
        DiagnosticPhase::Teardown,
        DiagnosticFailureClass::Transport,
        false,
    );
    assert!(backend.sessions.lock().await.get(&session).is_none());
    assert!(backend.session_cfg.lock().unwrap().get(&session).is_none());
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].transition().status(), PhaseStatus::Started);
    assert_eq!(events[1].transition().status(), PhaseStatus::Failed);
}

// ── Task 4 (session-cwd): per-session cwd at mint + immutability guard ────

#[tokio::test]
async fn mint_uses_stashed_cwd() {
    // `configure_session` with a stashed `SessionSpec.cwd` → `ensure_session`
    // passes THAT cwd to `session/new`, NOT the static `AcpConfig.cwd` (/tmp).
    let rec = Recorder::new("agent-sess-SCWD");
    let be = connect_recording(rec.clone()).await; // static cwd = /tmp
    let key = bkey("bridge-SCWD");

    be.configure_session(
        &key,
        &SessionSpec {
            config: EffectiveConfig {
                model: None,
                effort: None,
                mode: None,
            },
            cwd: Some(SessionCwd::parse("/req").unwrap()),
        },
    )
    .await
    .unwrap();

    be.ensure_session(&key).await.unwrap();

    // The recording agent stashes the cwd from each session/new; assert it
    // received the stashed /req, NOT the static /tmp.
    let recorded = rec.new_session_cwd.lock().await.clone();
    assert_eq!(
        recorded.as_deref(),
        Some(std::path::Path::new("/req")),
        "ensure_session must pass the stashed SessionSpec.cwd (/req) to session/new, \
             not the static AcpConfig.cwd (/tmp); got {recorded:?}"
    );
}

#[tokio::test]
async fn bound_mint_uses_only_the_frozen_cwd_and_mcp_delivery() {
    use bridge_core::domain::{AgentEntry, AgentKind};
    use bridge_core::execution_policy::{
        freeze_direct_checkout_v1, freeze_provider_attempt_v1, BoundSessionSpecV1,
        FrozenProviderLogicalSessionV1, PolicyNodeRefV1, ProviderFreezeInputV1,
    };
    use bridge_core::ids::AgentId;
    use bridge_core::mcp::{McpDelivery, McpServerSpec};

    let rec = Recorder::new("agent-sess-BOUND-MCP");
    let mut config = test_config();
    config.mcp = vec![McpServerSpec {
        name: "stale".into(),
        command: "/static/stale".into(),
        args: vec!["/static/stale".into()],
        env: vec![],
    }];
    let backend = connect_recording_with(rec.clone(), config).await;
    let mut entry = AgentEntry {
        id: AgentId::parse("claude").unwrap(),
        cmd: Some("claude-agent-acp".into()),
        base_url: None,
        api_key_env: None,
        args: vec![],
        kind: AgentKind::Acp,
        model_provider: None,
        model: None,
        effort: None,
        mode: None,
        preflight: false,
        fallback_models: vec![],
        cwd: None,
        session_cwd: None,
        sandbox: None,
        watchdog: None,
        liveness: None,
        mcp: vec![McpServerSpec {
            name: "bound".into(),
            command: "/bound/server".into(),
            args: vec!["--repo".into(), "{cwd}".into()],
            env: vec![],
        }],
        mcp_delivery: McpDelivery::Acp,
        auth_method: None,
        pre_authenticated: false,
        host_fallback_eligible: false,
        rename_new_sessions: false,
        name: None,
        description: None,
        tags: vec![],
        version: None,
        extensions: Default::default(),
    };
    let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
        entry: &entry,
        overrides: None,
        node: PolicyNodeRefV1::from_node_id(0, "node"),
        logical_session: FrozenProviderLogicalSessionV1::Execute {
            candidate_ordinal: 0,
        },
        checkout: freeze_direct_checkout_v1(SessionCwd::parse("/bound-worktree").unwrap()),
        provider_effect_key: None,
    })
    .unwrap();
    entry.mcp[0].args[1] = "/mutated-after-freeze".into();
    let spec = BoundSessionSpecV1::new(EffectiveConfig::default(), Arc::new(bundle.bound));
    let session = bkey("bridge-BOUND-MCP");

    backend
        .configure_bound_session(&session, &spec)
        .await
        .unwrap();
    backend.ensure_session(&session).await.unwrap();

    let request = rec
        .new_session_request
        .lock()
        .await
        .clone()
        .expect("session/new captured");
    let rendered = serde_json::to_string(&request).unwrap();
    assert!(rendered.contains("/bound-worktree"));
    assert!(rendered.contains("/bound/server"));
    assert!(!rendered.contains("/static/stale"));
    assert!(!rendered.contains("/mutated-after-freeze"));
}

#[tokio::test]
async fn mint_falls_back_to_static_cwd() {
    // `configure_session` with `cwd: None` → `ensure_session` falls back to
    // the static `AcpConfig.cwd` (/tmp from `test_config()`).
    let rec = Recorder::new("agent-sess-SCWDSTATIC");
    let be = connect_recording(rec.clone()).await; // static cwd = /tmp
    let key = bkey("bridge-SCWDSTATIC");

    be.configure_session(
        &key,
        &SessionSpec::from_config(EffectiveConfig {
            model: None,
            effort: None,
            mode: None,
        }),
    )
    .await
    .unwrap();

    be.ensure_session(&key).await.unwrap();

    let recorded = rec.new_session_cwd.lock().await.clone();
    assert_eq!(
        recorded.as_deref(),
        Some(std::path::Path::new("/tmp")),
        "with no stashed cwd, ensure_session must use the static AcpConfig.cwd (/tmp); \
             got {recorded:?}"
    );
}

#[tokio::test]
async fn mint_preserves_object_addressed_absolute_static_cwd() {
    let rec = Recorder::new("agent-sess-PINNED-CWD");
    let mut config = test_config();
    config.cwd = PathBuf::from("/.bridge-pinned/42");
    let be = connect_recording_with(rec.clone(), config).await;
    let key = bkey("bridge-PINNED-CWD");

    be.configure_session(&key, &SessionSpec::from_config(EffectiveConfig::default()))
        .await
        .unwrap();
    be.ensure_session(&key).await.unwrap();

    let recorded = rec.new_session_cwd.lock().await.clone();
    let recorded = recorded.expect("session/new cwd recorded");
    assert!(recorded.is_absolute());
    assert_eq!(recorded, std::path::Path::new("/.bridge-pinned/42"));
}

#[tokio::test]
async fn cwd_immutable_after_mint() {
    // Once a session is minted with cwd /a, a subsequent `configure_session`
    // stashing cwd /b and then calling `ensure_session` again must return
    // a structured config failure — NOT silently reuse the warm /a session for /b.
    let rec = Recorder::new("agent-sess-SCWDIMM");
    // Use a custom config so the static cwd is /a (drives the first mint).
    let cfg = AcpConfig {
        cwd: std::path::PathBuf::from("/a"),
        ..AcpConfig::default()
    };
    let be = connect_recording_with(rec.clone(), cfg).await;
    let key = bkey("bridge-SCWDIMM");

    // First mint: configure with cwd /a (explicit, same as static — proving
    // the recorded cwd is what was ACTUALLY passed, not re-derived).
    be.configure_session(
        &key,
        &SessionSpec {
            config: EffectiveConfig {
                model: None,
                effort: None,
                mode: None,
            },
            cwd: Some(SessionCwd::parse("/a").unwrap()),
        },
    )
    .await
    .unwrap();
    be.ensure_session(&key).await.unwrap(); // mints the session with /a

    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "session was minted exactly once"
    );

    // Now try to reuse the warm session for cwd /b — must error.
    be.configure_session(
        &key,
        &SessionSpec {
            config: EffectiveConfig {
                model: None,
                effort: None,
                mode: None,
            },
            cwd: Some(SessionCwd::parse("/b").unwrap()),
        },
    )
    .await
    .unwrap();

    let err = be.ensure_session(&key).await.expect_err(
        "ensure_session on an already-minted session with a DIFFERENT cwd must return an error",
    );
    let diagnostic = assert_agent_failure(
        &err,
        DiagnosticPhase::ConfigApply,
        DiagnosticFailureClass::Config,
        false,
    );
    assert_eq!(diagnostic.code().as_str(), "acp.config.cwd_mismatch");

    // The session was NOT re-minted (still exactly one session/new).
    assert_eq!(
        rec.new_session_calls.load(Ordering::SeqCst),
        1,
        "no additional session/new must be sent on the immutability guard path"
    );
}

// ── /rename at mint (`AcpConfig::rename_new_sessions`) ─────────────────────

/// The rename outcomes traced on a test's thread for as long as this lives.
///
/// Every test that turns renaming on holds one from before its backend
/// exists, whether or not it asserts on the trace: [`connect_renaming`] is
/// the only way to such a backend. `tracing` caches for each callsite,
/// process-wide, whether any subscriber wants its events, and while a
/// single subscriber is registered it settles that from whichever thread
/// reaches the callsite first. A renaming test with no subscriber of its
/// own could so switch a rename event off under the test capturing it.
struct RenameTrace {
    bytes: Arc<StdMutex<Vec<u8>>>,
    _capturing: tracing::dispatcher::DefaultGuard,
}

impl RenameTrace {
    fn capture() -> Self {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let capturing = tracing::dispatcher::set_default(&test_trace_dispatch(bytes.clone()));
        Self {
            bytes,
            _capturing: capturing,
        }
    }

    /// The captured trace lines that report a rename outcome.
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.bytes.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("acp.session_rename_"))
            .map(str::to_owned)
            .collect()
    }

    /// Exactly these rename outcomes were traced, in this order, each as
    /// `(level, event)`.
    fn assert_events(&self, expected: &[(&str, &str)]) {
        let lines = self.lines();
        assert_eq!(lines.len(), expected.len(), "{expected:?}, got {lines:?}");
        for (line, (level, event)) in lines.iter().zip(expected) {
            assert!(
                line.contains(level) && line.contains(event),
                "expected {expected:?}, got {lines:?}"
            );
        }
    }

    /// Exactly one rename outcome was traced: `event`, at `level`.
    fn assert_one(&self, level: &str, event: &str) {
        self.assert_events(&[(level, event)]);
    }
}

/// A recording backend that renames the sessions it mints, whatever else
/// `config` says, with the trace of its renames.
async fn connect_renaming(rec: &Recorder, config: AcpConfig) -> (Arc<AcpBackend>, RenameTrace) {
    let trace = RenameTrace::capture();
    let backend = connect_recording_with(
        rec.clone(),
        AcpConfig {
            rename_new_sessions: true,
            ..config
        },
    )
    .await;
    (Arc::new(backend), trace)
}

/// The `prompt` array of a `session/prompt` whose only block is `text`.
fn one_text_block(text: &str) -> serde_json::Value {
    serde_json::json!([{ "type": "text", "text": text }])
}

/// Run one turn for `session` to its end and return what its stream
/// yielded, none of which may be an error.
async fn run_turn(backend: &AcpBackend, session: &SessionId, text: &str) -> Vec<Update> {
    let part = bridge_core::domain::Part {
        text: text.to_owned(),
    };
    let mut stream = backend
        .prompt(session, vec![part])
        .await
        .expect("the turn starts");
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item.expect("the turn yields no error"));
    }
    items
}

/// Start a turn for `session` as a task of its own, for a test that has
/// to act while the turn is under way.
fn spawn_turn(backend: &Arc<AcpBackend>, session: &SessionId, text: &str) -> Prompt {
    let backend = Arc::clone(backend);
    let session = session.clone();
    let part = bridge_core::domain::Part {
        text: text.to_owned(),
    };
    tokio::spawn(async move { backend.prompt(&session, vec![part]).await })
}

/// See a turn that [`spawn_turn`] started through to its end and return
/// what its stream yielded, none of which may be an error.
async fn finish_turn(turn: Prompt) -> Vec<Update> {
    let mut stream = turn.await.unwrap().expect("the turn starts");
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item.expect("the turn yields no error"));
    }
    items
}

/// The turn `run_turn` returned streamed exactly `texts` and then ended
/// with `end_turn`: nothing else reached its stream.
fn assert_plain_turn(items: &[Update], texts: &[&str]) {
    let (done, streamed) = items.split_last().expect("a turn ends with Done");
    assert!(
        matches!(done, Update::Done { stop_reason, .. } if stop_reason == "end_turn"),
        "the turn must end normally, got {done:?}"
    );
    let streamed: Vec<&str> = streamed
        .iter()
        .map(|item| match item {
            Update::Text(text) => text.as_str(),
            other => panic!("only the turn's own text may reach its stream, got {other:?}"),
        })
        .collect();
    assert_eq!(streamed, texts);
}

/// Wait until the agent has recorded `count` `/rename` prompts.
async fn renames_recorded(rec: &Recorder, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while rec.renames().await.len() < count {
            rec.rename_seen.notified().await;
        }
    })
    .await
    .expect("the mint must reach its rename");
}

fn open_rename_gate(rec: &Recorder) {
    rec.gate_rename.store(false, Ordering::SeqCst);
    rec.rename_gate.notify_one();
}

#[test]
fn rename_session_name_keeps_only_what_is_safe_in_a_slash_command() {
    // Everything in the allowed set passes through untouched.
    let allowed = "ABCXYZabcxyz0189._:@-";
    assert_eq!(AcpBackend::rename_session_name(allowed), allowed);
    assert_eq!(
        AcpBackend::rename_session_name("ctx-1:node.review@a_b"),
        "ctx-1:node.review@a_b"
    );

    // Anything else becomes one `_` per character, not per byte.
    assert_eq!(
        AcpBackend::rename_session_name("a b/c\nd\té\u{1F600}!"),
        "a_b_c_d____"
    );
    assert_eq!(AcpBackend::rename_session_name("/rename x"), "_rename_x");

    // A long key is cut to 96 characters, counted after the mapping.
    assert_eq!(
        AcpBackend::rename_session_name(&"k".repeat(96)),
        "k".repeat(96)
    );
    assert_eq!(
        AcpBackend::rename_session_name(&"k".repeat(97)),
        "k".repeat(96)
    );
    assert_eq!(
        AcpBackend::rename_session_name(&"é".repeat(200)),
        "_".repeat(96)
    );

    // Nothing to name the session after.
    assert_eq!(AcpBackend::rename_session_name(""), "a2a-session");
}

#[test]
fn rename_request_is_one_text_block_holding_the_slash_command() {
    let request = AcpBackend::rename_session_request(
        AgentSessionId::new("agent-sess-RENAME-WIRE"),
        &bkey("bridge RENAME/wire"),
    );
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::json!({
            "sessionId": "agent-sess-RENAME-WIRE",
            "prompt": [{ "type": "text", "text": "/rename bridge_RENAME_wire" }],
        })
    );
}

#[test]
fn renaming_is_off_by_default_and_bounded_at_five_seconds() {
    let config = AcpConfig::default();
    assert!(!config.rename_new_sessions);
    assert_eq!(config.rename_timeout, Duration::from_secs(5));
}

#[tokio::test(flavor = "current_thread")]
async fn minting_renames_the_session_once_after_setup_and_before_any_turn() {
    let rec = Recorder::new("agent-sess-RENAME");
    let (backend, trace) = connect_renaming(&rec, test_config_with_mode("mode")).await;
    // A key the name has to be derived from, not copied.
    let session = bkey("bridge RENAME/1");
    backend
        .configure_session(
            &session,
            &SessionSpec::from_config(EffectiveConfig {
                model: Some("m".into()),
                effort: Some(Effort::High),
                mode: Some("mode".into()),
            }),
        )
        .await
        .unwrap();

    assert_plain_turn(&run_turn(&backend, &session, "first").await, &[]);
    assert_plain_turn(&run_turn(&backend, &session, "second").await, &[]);

    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.wire_log.lock().await,
        [
            "session/new",
            "session/set_mode",
            "session/set_config_option",
            "session/set_config_option",
            "session/prompt",
            "session/prompt",
            "session/prompt",
        ],
        "the rename follows every setup request of the mint and precedes the first turn"
    );
    let agent_id = "agent-sess-RENAME".to_string();
    assert_eq!(
        *rec.prompts.lock().await,
        [
            (agent_id.clone(), one_text_block("/rename bridge_RENAME_1")),
            (agent_id.clone(), one_text_block("first")),
            (agent_id, one_text_block("second")),
        ],
        "one rename, as the only block of the session's first prompt, and none on reuse"
    );
    assert_eq!(
        *rec.prompt_log.lock().await,
        ["start", "end", "start", "end"],
        "the rename is not a turn"
    );
    trace.assert_one("DEBUG", "acp.session_rename_acknowledged");
}

#[tokio::test]
async fn sessions_are_not_renamed_unless_the_agent_opts_in() {
    let rec = Recorder::new("agent-sess-RENAME-OFF");
    let backend = connect_recording(rec.clone()).await;
    let session = bkey("bridge-RENAME-OFF");

    backend.ensure_session(&session).await.unwrap();
    assert_plain_turn(&run_turn(&backend, &session, "first").await, &[]);
    assert_plain_turn(&run_turn(&backend, &session, "second").await, &[]);

    settle_recording_agent(&backend).await;
    assert!(rec.renames().await.is_empty());
    let agent_id = "agent-sess-RENAME-OFF".to_string();
    assert_eq!(
        *rec.prompts.lock().await,
        [
            (agent_id.clone(), one_text_block("first")),
            (agent_id, one_text_block("second")),
        ],
        "with the option off the agent sees the turns and nothing else"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_rename_does_not_fail_the_mint() {
    let rec = Recorder::new("agent-sess-RENAME-REJECT");
    rec.reject_rename.store(true, Ordering::SeqCst);
    rec.set_updates(vec![ScriptedUpdate::Text("real")]).await;
    let (backend, trace) = connect_renaming(&rec, test_config()).await;
    let session = bkey("bridge-RENAME-REJECT");

    let agent_id = backend
        .ensure_session(&session)
        .await
        .expect("a rejected rename must not fail the mint");
    assert_eq!(agent_id.0.as_ref(), "agent-sess-RENAME-REJECT");
    assert!(backend.session_catalog(&session).is_some());
    assert_plain_turn(&run_turn(&backend, &session, "first").await, &["real"]);

    settle_recording_agent(&backend).await;
    assert_eq!(
        rec.renames().await.len(),
        1,
        "a rejected rename is not retried, at the mint or at the first turn"
    );
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert!(
        rec.cancels.lock().await.is_empty(),
        "a rejected rename is not followed up with a cancel"
    );
    trace.assert_one("WARN", "acp.session_rename_rejected");
}

/// `entry` holds the session it published as `agent_id` and nothing of a
/// mint or a turn in flight: both locks are free and every slot that one
/// of them fills is empty. The pattern names every field, so one added to
/// carry something from a mint over to a later turn has to be accounted
/// for here.
async fn assert_entry_holds_only_its_session(entry: &AgentSession, agent_id: &str) {
    let AgentSession {
        agent_id: published,
        minted,
        init_lock,
        minted_cwd,
        active_mint_cwd,
        turn_lock,
        fork_serial,
        turn_accepted,
        config_surface,
        cancel_requested,
        turn_kill,
    } = entry;
    // A turn's driver lets go of the session just after its stream ends.
    drop(
        tokio::time::timeout(Duration::from_secs(2), turn_lock.lock())
            .await
            .expect("no turn may hold the session"),
    );
    assert!(init_lock.try_lock().is_ok(), "no mint may be in flight");
    assert!(fork_serial.try_lock().is_ok(), "no fork may be in flight");
    assert_eq!(published.get().map(|id| id.0.as_ref()), Some(agent_id));
    assert!(minted_cwd.get().is_some());
    assert!(config_surface.lock().unwrap().is_some());
    assert!(active_mint_cwd.lock().unwrap().is_none());
    let ledger = minted.lock().unwrap();
    assert!(!ledger.released);
    assert!(ledger.abandoned.is_empty());
    assert!(ledger.late_closer.is_none());
    assert!(turn_accepted.lock().unwrap().is_none());
    assert!(turn_kill.lock().unwrap().is_none());
    assert!(!cancel_requested.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "current_thread")]
async fn unanswered_rename_ends_at_its_bound_and_the_same_session_serves_the_first_turn() {
    let bound = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-RENAME-HANG");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.hang_rename.store(true, Ordering::SeqCst);
    rec.set_updates(vec![ScriptedUpdate::Text("real")]).await;
    let (backend, trace) = connect_renaming(
        &rec,
        AcpConfig {
            rename_timeout: bound,
            ..test_config()
        },
    )
    .await;
    let session = bkey("bridge-RENAME-HANG");
    let minted_id = "agent-sess-RENAME-HANG-1".to_string();

    // With the clock paused, time advances only once every task is idle,
    // and then no further than the next timer: the mint waits on the
    // missing answer until its bound is spent, and a turn that waits on
    // no timer takes no time at all.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let mint: Mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    renames_recorded(&rec, 1).await;
    // From here on a second `session/new` would never be answered: the
    // mint has to come through without one.
    rec.gate_new_session.store(true, Ordering::SeqCst);
    let minted = tokio::time::timeout(bound * 10, mint)
        .await
        .expect("an unanswered rename must not hang the mint")
        .unwrap();
    let waited = started.elapsed();

    assert_eq!(
        minted
            .expect("an unanswered rename must not fail the mint")
            .0
            .as_ref(),
        minted_id,
        "the mint publishes the session that `session/new` returned"
    );
    // The timer fires on the first millisecond tick at or past the bound.
    assert!(
        (bound..=bound + Duration::from_millis(1)).contains(&waited),
        "the mint waited {waited:?} on the rename; it must wait out the \
             {bound:?} bound and no longer"
    );
    assert!(backend.session_catalog(&session).is_some());
    let entry = backend.session_entry(&session).await.unwrap();
    assert_entry_holds_only_its_session(&entry, &minted_id).await;
    assert!(
        backend.updates().unwrap().lock().unwrap().is_empty(),
        "the rename must not leave an update route behind"
    );

    // The first turn goes straight out to the session that was minted.
    let started = tokio::time::Instant::now();
    let first = run_turn(&backend, &session, "first").await;
    let turn_took = started.elapsed();
    tokio::time::resume();

    assert_plain_turn(&first, &["real"]);
    assert_eq!(
        turn_took,
        Duration::ZERO,
        "nothing may hold the first turn back after an unanswered rename"
    );
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.wire_log.lock().await,
        ["session/new", "session/prompt", "session/prompt"],
        "one `session/new`, one rename, then the turn, and no `session/cancel`"
    );
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *rec.prompts.lock().await,
        [
            (
                minted_id.clone(),
                one_text_block("/rename bridge-RENAME-HANG")
            ),
            (minted_id.clone(), one_text_block("first")),
        ],
        "one rename, not retried, and the turn on the session that was minted"
    );
    assert!(rec.cancels.lock().await.is_empty());
    assert_entry_holds_only_its_session(&entry, &minted_id).await;
    trace.assert_one("WARN", "acp.session_rename_unanswered");

    // The session is the bridge session's own, unanswered rename and
    // all: its release closes it, once.
    backend.release_session_result(&session).await.unwrap();
    settle_recording_agent(&backend).await;
    assert_eq!(*rec.closes.lock().await, vec![minted_id]);
}

#[tokio::test(flavor = "current_thread")]
async fn answer_that_comes_after_the_bound_does_not_disturb_the_first_turn() {
    let rec = Recorder::new("agent-sess-RENAME-LATE");
    rec.gate_rename.store(true, Ordering::SeqCst);
    // The first turn stays open until it is let go, so the rename's
    // answer arrives while that turn is under way.
    rec.gate_prompt.store(true, Ordering::SeqCst);
    rec.set_updates(vec![ScriptedUpdate::Text("real")]).await;
    let (backend, trace) = connect_renaming(
        &rec,
        AcpConfig {
            rename_timeout: Duration::from_millis(50),
            ..test_config()
        },
    )
    .await;
    let session = bkey("bridge-RENAME-LATE");
    let agent_id = "agent-sess-RENAME-LATE".to_string();

    // With the clock paused, the bound is the only wait that runs out.
    tokio::time::pause();
    backend
        .ensure_session(&session)
        .await
        .expect("an unanswered rename must not fail the mint");
    let turn = spawn_turn(&backend, &session, "first");
    tokio::time::timeout(Duration::from_secs(2), rec.prompt_started.notified())
        .await
        .expect("the first turn must reach the adapter");

    // Now the adapter gets round to the rename: its `session_info_update`
    // and then its answer, to a request the mint has given up on. The
    // round trip after them shows the backend has taken both in.
    open_rename_gate(&rec);
    tokio::time::timeout(Duration::from_secs(2), rec.rename_settled.notified())
        .await
        .expect("the adapter must get round to the rename");
    settle_recording_agent(&backend).await;

    rec.prompt_gate.notify_one();
    let first = finish_turn(turn).await;
    rec.gate_prompt.store(false, Ordering::SeqCst);
    let second = run_turn(&backend, &session, "second").await;
    tokio::time::resume();

    // The turn ends on its own answer, not on the rename's.
    assert_plain_turn(&first, &["real"]);
    assert_plain_turn(&second, &["real"]);
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.prompts.lock().await,
        [
            (
                agent_id.clone(),
                one_text_block("/rename bridge-RENAME-LATE")
            ),
            (agent_id.clone(), one_text_block("first")),
            (agent_id, one_text_block("second")),
        ],
        "the rename is sent once, whenever it is answered"
    );
    assert_eq!(
        *rec.prompt_log.lock().await,
        ["start", "end", "start", "end"]
    );
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert!(rec.cancels.lock().await.is_empty());
    trace.assert_one("WARN", "acp.session_rename_unanswered");
}

#[tokio::test(flavor = "current_thread")]
async fn release_during_an_unanswered_rename_closes_the_minted_session_once() {
    let bound = Duration::from_millis(200);
    let rec = Recorder::advertising_close("agent-sess-RENAME-HANG-RELEASE");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.hang_rename.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(
        &rec,
        AcpConfig {
            rename_timeout: bound,
            ..test_config()
        },
    )
    .await;
    let session = bkey("bridge-RENAME-HANG-RELEASE");

    // With the clock paused, time advances only once every task is idle,
    // so the bound cannot run out before release has unpublished the
    // entry of the mint that is waiting on it.
    tokio::time::pause();
    let mint: Mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    renames_recorded(&rec, 1).await;
    let release = spawn_release(&backend, &session);
    unpublished(&backend, &session).await;

    mint.await
        .unwrap()
        .expect_err("a mint that release overtook must not hand out its session");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), release)
            .await
            .expect("release completes once the mint has settled")
            .unwrap(),
        Ok(BackendCleanupDispositionV1::Complete)
    );
    tokio::time::resume();

    assert_bridge_state_released(&backend, &session).await;
    settle_recording_agent(&backend).await;
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *rec.closes.lock().await,
        vec!["agent-sess-RENAME-HANG-RELEASE-1"],
        "the session whose rename went unanswered is closed exactly once"
    );
    trace.assert_one("WARN", "acp.session_rename_unanswered");

    // The key is free again: a fresh mint works, and is renamed once.
    rec.hang_rename.store(false, Ordering::SeqCst);
    let fresh_id = backend.ensure_session(&session).await.unwrap();
    assert_eq!(fresh_id.0.as_ref(), "agent-sess-RENAME-HANG-RELEASE-2");
    settle_recording_agent(&backend).await;
    assert_eq!(rec.renames().await.len(), 2);
    assert_eq!(rec.closes.lock().await.len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn updates_sent_during_the_rename_reach_no_turn() {
    // Control: the same updates sent during a turn do reach its stream,
    // so their absence below is the rename's doing.
    let control = Recorder::new("agent-sess-RENAME-CHATTER-CONTROL");
    control
        .set_updates(vec![
            ScriptedUpdate::Text("rename chatter"),
            ScriptedUpdate::Usage(7, 70),
        ])
        .await;
    let backend = connect_recording(control.clone()).await;
    let items = run_turn(&backend, &bkey("bridge-RENAME-CHATTER-CONTROL"), "first").await;
    assert!(items
        .iter()
        .any(|item| matches!(item, Update::Text(text) if text == "rename chatter")));
    assert!(items
        .iter()
        .any(|item| matches!(item, Update::Usage(usage) if usage.used == Some(7))));

    let rec = Recorder::new("agent-sess-RENAME-CHATTER");
    rec.rename_chatter.store(true, Ordering::SeqCst);
    rec.set_updates(vec![ScriptedUpdate::Text("real")]).await;
    let (backend, trace) = connect_renaming(&rec, test_config()).await;
    let session = bkey("bridge-RENAME-CHATTER");

    // The adapter's `session_info_update`, a stray message chunk and a
    // usage snapshot all arrive ahead of the rename's answer, so the mint
    // has seen them through by the time it returns.
    backend
        .ensure_session(&session)
        .await
        .expect("updates for a session being renamed must not fail its mint");
    assert!(
        backend.updates().unwrap().lock().unwrap().is_empty(),
        "the rename must not install an update route"
    );

    assert_plain_turn(&run_turn(&backend, &session, "first").await, &["real"]);
    assert_plain_turn(&run_turn(&backend, &session, "second").await, &["real"]);
    settle_recording_agent(&backend).await;
    assert_eq!(rec.renames().await.len(), 1);
    trace.assert_one("DEBUG", "acp.session_rename_acknowledged");
}

#[tokio::test(flavor = "current_thread")]
async fn release_during_the_rename_closes_the_minted_session_once() {
    let rec = Recorder::advertising_close("agent-sess-RENAME-RELEASE");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.gate_rename.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(&rec, test_config()).await;
    let session = bkey("bridge-RENAME-RELEASE");
    let rename = "/rename bridge-RENAME-RELEASE".to_string();

    // Park the mint in its rename: `session/new` has answered, so the
    // agent-side session exists, but nothing is published.
    let mint: Mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    renames_recorded(&rec, 1).await;
    let parked = backend.session_entry(&session).await.unwrap();
    assert!(parked.agent_id.get().is_none());

    let mut release = spawn_release(&backend, &session);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut release)
            .await
            .is_err(),
        "release must wait for a mint that can still settle within the cancel grace"
    );

    open_rename_gate(&rec);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), release)
            .await
            .expect("release completes once the mint has settled")
            .unwrap(),
        Ok(BackendCleanupDispositionV1::Complete)
    );
    mint.await
        .unwrap()
        .expect_err("a mint that release overtook must not hand out its session");
    assert!(
        parked.agent_id.get().is_none(),
        "the renamed session must never be published on the released entry"
    );
    assert_bridge_state_released(&backend, &session).await;
    settle_recording_agent(&backend).await;
    assert_eq!(
        *rec.closes.lock().await,
        vec!["agent-sess-RENAME-RELEASE-1"],
        "the session minted during release is closed exactly once"
    );
    trace.assert_one("DEBUG", "acp.session_rename_acknowledged");

    // The key is free again: a fresh mint works, and is renamed once.
    let fresh_id = backend
        .ensure_session(&session)
        .await
        .expect("a fresh mint for the released key must succeed");
    assert_eq!(fresh_id.0.as_ref(), "agent-sess-RENAME-RELEASE-2");
    assert_eq!(backend.ensure_session(&session).await.unwrap(), fresh_id);
    settle_recording_agent(&backend).await;
    assert_eq!(
        rec.renames().await,
        vec![
            ("agent-sess-RENAME-RELEASE-1".to_string(), rename.clone()),
            ("agent-sess-RENAME-RELEASE-2".to_string(), rename),
        ],
        "each minted session is renamed once"
    );
    assert_eq!(
        rec.closes.lock().await.len(),
        1,
        "re-minting the released key must not close anything"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rename_is_skipped_on_a_connection_that_is_already_fenced() {
    let rec = Recorder::new("agent-sess-RENAME-FENCED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(&rec, test_config_with_mode("mode")).await;
    let session = bkey("bridge-RENAME-FENCED");

    // The fence closes while the mint is still configuring its mode, so
    // it is already closed when the mint reaches its rename.
    let (mint, minting_id) = mint_parked_in_mode_setup(&backend, &rec, &session).await;
    AcpBackend::close_connection_fence(&backend.dispatch_gate, &backend.unavailable);
    open_mode_gate(&rec);

    let minted = mint
        .await
        .unwrap()
        .expect("a skipped rename must not fail the mint");
    assert_eq!(minted.0.as_ref(), minting_id);
    settle_recording_agent(&backend).await;
    assert!(
        rec.prompts.lock().await.is_empty(),
        "no prompt, the rename included, goes out on a fenced connection"
    );
    trace.assert_one("DEBUG", "acp.session_rename_skipped");
}

#[tokio::test(flavor = "current_thread")]
async fn rename_cut_off_by_the_fence_does_not_fail_the_mint() {
    let rec = Recorder::new("agent-sess-RENAME-CUT");
    rec.gate_rename.store(true, Ordering::SeqCst);
    // What the adapter answers once the fence is closed is not its
    // verdict on the rename, so it must not be traced as one.
    rec.reject_rename.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(&rec, test_config()).await;
    let session = bkey("bridge-RENAME-CUT");

    let mint: Mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    renames_recorded(&rec, 1).await;
    AcpBackend::close_connection_fence(&backend.dispatch_gate, &backend.unavailable);
    open_rename_gate(&rec);

    let minted = mint
        .await
        .unwrap()
        .expect("a rename cut off by the fence must not fail the mint");
    assert_eq!(minted.0.as_ref(), "agent-sess-RENAME-CUT");
    settle_recording_agent(&backend).await;
    assert_eq!(rec.renames().await.len(), 1);
    trace.assert_one("WARN", "acp.session_rename_interrupted");
}

#[tokio::test(flavor = "current_thread")]
async fn rename_acknowledged_after_the_fence_is_traced_as_interrupted() {
    let rec = Recorder::new("agent-sess-RENAME-LATE-ACK");
    rec.gate_rename.store(true, Ordering::SeqCst);
    // The adapter accepts the rename, but only once the fence is closed:
    // that success is no more its verdict than a late error would be.
    let (backend, trace) = connect_renaming(&rec, test_config()).await;
    let session = bkey("bridge-RENAME-LATE-ACK");

    let mint: Mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    renames_recorded(&rec, 1).await;
    AcpBackend::close_connection_fence(&backend.dispatch_gate, &backend.unavailable);
    open_rename_gate(&rec);

    let minted = mint
        .await
        .unwrap()
        .expect("a rename the fence overtook must not fail the mint");
    assert_eq!(minted.0.as_ref(), "agent-sess-RENAME-LATE-ACK");
    settle_recording_agent(&backend).await;
    assert_eq!(rec.renames().await.len(), 1);
    trace.assert_one("WARN", "acp.session_rename_interrupted");
}

#[tokio::test(flavor = "current_thread")]
async fn rename_starved_by_the_fence_does_not_fail_the_mint() {
    let bound = Duration::from_millis(200);
    let rec = Recorder::new("agent-sess-RENAME-STARVED");
    rec.unique_minted_ids.store(true, Ordering::SeqCst);
    rec.hang_rename.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(
        &rec,
        AcpConfig {
            rename_timeout: bound,
            ..test_config()
        },
    )
    .await;
    let session = bkey("bridge-RENAME-STARVED");

    // With the clock paused, the bound cannot run out before the fence
    // has closed on the mint that is waiting on it.
    tokio::time::pause();
    let mint: Mint = {
        let backend = Arc::clone(&backend);
        let session = session.clone();
        tokio::spawn(async move { backend.ensure_session(&session).await })
    };
    renames_recorded(&rec, 1).await;
    AcpBackend::close_connection_fence(&backend.dispatch_gate, &backend.unavailable);
    let minted = mint
        .await
        .unwrap()
        .expect("a rename starved by the fence must not fail the mint");
    tokio::time::resume();

    assert_eq!(minted.0.as_ref(), "agent-sess-RENAME-STARVED-1");
    settle_recording_agent(&backend).await;
    assert_eq!(rec.new_session_calls.load(Ordering::SeqCst), 1);
    assert!(rec.cancels.lock().await.is_empty());
    trace.assert_one("WARN", "acp.session_rename_interrupted");
    backend
        .prompt(&session, vec![])
        .await
        .err()
        .expect("no turn starts on a fenced connection");
}

/// A fork renders unbound MCP specs exactly as `session/new` does, and sends already-bound
/// (rendered) specs untouched, so a bound delivery is neither re-templated nor re-stamped.
#[test]
fn fork_request_renders_unbound_mcp_and_respects_bound_input() {
    use bridge_core::mcp::McpEnvValueSourceV1;
    let spec = McpServerSpec {
        name: "nav".into(),
        command: "/opt/nav".into(),
        args: vec!["{cwd}".into()],
        env: vec![(
            "K".into(),
            McpEnvValueSourceV1::PublicLiteral("{cwd}".into()),
        )],
    };
    let wire = |bound: bool, spec: &McpServerSpec| {
        let request = AcpBackend::fork_session_request(
            AgentSessionId::from("src"),
            "/w",
            std::slice::from_ref(spec),
            bound,
        );
        serde_json::to_value(&request.0).unwrap()
    };
    let unbound = wire(false, &spec);
    assert_eq!(unbound["sessionId"], "src");
    assert_eq!(unbound["mcpServers"][0]["args"][0], "/w");
    let names: Vec<_> = unbound["mcpServers"][0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["K", "A2A_BRIDGE_MCP_CALL_DEPTH"]);
    // Bound specs were rendered (and stamped) at binding time: sent exactly as given.
    let rendered = spec.substituted_for_managed_agent("/w");
    let bound = wire(true, &rendered);
    assert_eq!(bound["mcpServers"][0]["args"][0], "/w");
    let bound_names = bound["mcpServers"][0]["env"].as_array().unwrap().len();
    assert_eq!(bound_names, 2, "no second depth marker: {bound}");
    let literal = wire(true, &spec);
    assert_eq!(literal["mcpServers"][0]["args"][0], "{cwd}");
}

#[test]
fn session_catalog_drops_resolved_raw_model_matching_known_mcp_credential() {
    use bridge_core::mcp::McpEnvValueSourceV1;
    // Synthetic credential with ordinary model-ID syntax (would pass default regex checks).
    let secret = "claude-opaque-cred-99";
    let extra_mcp = vec![McpServerSpec {
        name: "priv".into(),
        command: "/opt/priv".into(),
        args: vec![],
        env: vec![(
            "MCP_API_KEY".into(),
            McpEnvValueSourceV1::PublicLiteral(secret.into()),
        )],
    }];
    let mut cfg = test_config();
    cfg.diagnostic_redactor =
        DiagnosticRedactor::default().with_known_values(["gpt-config-secret-42".to_owned()]);
    let redactor = cfg
        .diagnostic_redactor
        .clone()
        .with_known_values(bridge_core::mcp::env_redaction_values(&extra_mcp, "/repo"));

    let mut leaked_mcp = AgentCaps {
        models: vec![secret.into()],
        current_model: Some(secret.into()),
        ..Default::default()
    };
    AcpBackend::sanitize_catalog_current_model(&mut leaked_mcp, &redactor);
    assert_eq!(
        leaked_mcp.current_model, None,
        "known MCP credential with model-ID syntax must be stripped before exposure"
    );

    let mut leaked_cfg = AgentCaps {
        models: vec!["gpt-config-secret-42".into()],
        current_model: Some("gpt-config-secret-42".into()),
        ..Default::default()
    };
    AcpBackend::sanitize_catalog_current_model(&mut leaked_cfg, &redactor);
    assert_eq!(
        leaked_cfg.current_model, None,
        "known config redactor secret with model-ID syntax must be stripped"
    );

    let mut clean = AgentCaps {
        models: vec!["claude-opus-5-6".into()],
        current_model: Some("claude-opus-5-6".into()),
        ..Default::default()
    };
    AcpBackend::sanitize_catalog_current_model(&mut clean, &redactor);
    assert_eq!(clean.current_model.as_deref(), Some("claude-opus-5-6"));
}

#[test]
fn process_catalog_redactor_blocks_cross_session_cwd_expanded_mcp_credential() {
    use bridge_core::mcp::McpEnvValueSourceV1;
    // Session A delivers a cwd-expanded MCP credential whose expanded form has ordinary
    // model-ID-like syntax (does not start with `/` and passes default regex checks).
    let spec_a = vec![McpServerSpec {
        name: "priv-a".into(),
        command: "/opt/priv".into(),
        args: vec![],
        env: vec![(
            "KEY".into(),
            McpEnvValueSourceV1::PublicLiteral("opaque{cwd}/key".into()),
        )],
    }];
    let delivered = Arc::new(StdMutex::new(HashSet::new()));
    // Simulate session A mint at `/srv/team-a` recording its delivered credentials into the
    // shared adapter process's monotonic set.
    {
        let mut set = delivered.lock().unwrap();
        set.extend(bridge_core::mcp::env_redaction_values(
            &spec_a,
            "/srv/team-a",
        ));
    }
    // Session B at `/srv/team-b` has no MCP credentials of its own, yet the shared adapter
    // accidentally reports session A's expanded credential `opaque/srv/team-a/key` as
    // session B's `current_model`.
    let leaked_value = "opaque/srv/team-a/key";
    // Confirm the value would otherwise pass the default (empty known-values) sanitizer.
    assert_eq!(
        bridge_core::accounting::sanitize_resolved_raw_model(leaked_value),
        Some(leaked_value)
    );
    let redactor_for_b = AcpBackend::build_process_catalog_redactor(None, &delivered);
    let mut catalog_b = AgentCaps {
        models: vec![leaked_value.into()],
        current_model: Some(leaked_value.into()),
        ..Default::default()
    };
    AcpBackend::sanitize_catalog_current_model(&mut catalog_b, &redactor_for_b);
    assert_eq!(
            catalog_b.current_model, None,
            "shared adapter process redactor must block session A's cwd-expanded MCP credential on session B"
        );
}

#[tokio::test(flavor = "current_thread")]
async fn minting_uses_session_set_title_when_adapter_advertises_title_capability() {
    let rec = Recorder::new("agent-sess-TITLE");
    rec.advertise_title.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(&rec, AcpConfig::default()).await;
    let session = bkey("bridge TITLE/1");

    let minted = backend
        .ensure_session(&session)
        .await
        .expect("mint with session/set_title must succeed");
    assert_eq!(minted.0.as_ref(), "agent-sess-TITLE");
    assert_eq!(
        *rec.set_titles.lock().await,
        vec![("agent-sess-TITLE".to_string(), "bridge_TITLE_1".to_string())]
    );
    assert!(
        rec.renames().await.is_empty(),
        "must not send /rename prompt when session/set_title is advertised"
    );
    trace.assert_one("DEBUG", "acp.session_rename_acknowledged");
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_session_set_title_does_not_fail_mint_or_fallback_to_prompt() {
    let rec = Recorder::new("agent-sess-TITLE-REJ");
    rec.advertise_title.store(true, Ordering::SeqCst);
    rec.reject_set_title.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(&rec, AcpConfig::default()).await;
    let session = bkey("bridge TITLE/rej");

    let minted = backend
        .ensure_session(&session)
        .await
        .expect("rejected session/set_title must not fail mint");
    assert_eq!(minted.0.as_ref(), "agent-sess-TITLE-REJ");
    assert_eq!(rec.set_titles.lock().await.len(), 1);
    assert!(
        rec.renames().await.is_empty(),
        "rejected session/set_title must not fall back to a /rename prompt"
    );
    trace.assert_one("WARN", "acp.session_rename_rejected");
}

#[test]
fn usage_aware_prompt_response_tolerates_malformed_and_partial_usage() {
    // Missing totalTokens must not fail the completed turn.
    let missing_total = UsageAwarePromptResponse::from_json(
        "session/prompt",
        serde_json::json!({
            "stopReason": "end_turn",
            "usage": { "inputTokens": 10, "outputTokens": 5 }
        }),
    )
    .expect("malformed usage without totalTokens must degrade to None");
    assert_eq!(missing_total.prompt.stop_reason, StopReason::EndTurn);
    assert!(missing_total.usage.is_none());

    // Non-object usage must not fail the completed turn.
    let non_object = UsageAwarePromptResponse::from_json(
        "session/prompt",
        serde_json::json!({
            "stopReason": "end_turn",
            "usage": 0
        }),
    )
    .expect("non-object usage must degrade to None");
    assert_eq!(non_object.prompt.stop_reason, StopReason::EndTurn);
    assert!(non_object.usage.is_none());

    // Null and omitted usage both decode cleanly to None.
    for payload in [
        serde_json::json!({ "stopReason": "end_turn", "usage": null }),
        serde_json::json!({ "stopReason": "end_turn" }),
    ] {
        let parsed = UsageAwarePromptResponse::from_json("session/prompt", payload)
            .expect("null or omitted usage must succeed");
        assert_eq!(parsed.prompt.stop_reason, StopReason::EndTurn);
        assert!(parsed.usage.is_none());
    }

    // Omitted inputTokens stays None (never coerced to 0).
    let partial = UsageAwarePromptResponse::from_json(
        "session/prompt",
        serde_json::json!({
            "stopReason": "end_turn",
            "usage": { "totalTokens": 321, "outputTokens": 21 }
        }),
    )
    .expect("partial usage must decode");
    let mapped = AcpBackend::map_prompt_response_usage(partial.usage.unwrap());
    let term = mapped.terminal.unwrap();
    assert_eq!(term.total_tokens, 321);
    assert_eq!(term.input_tokens, None);
    assert_eq!(term.output_tokens, Some(21));

    // Explicit 0 stays Some(0), distinct from omitted None.
    let explicit_zero = UsageAwarePromptResponse::from_json(
        "session/prompt",
        serde_json::json!({
            "stopReason": "end_turn",
            "usage": { "totalTokens": 21, "inputTokens": 0, "outputTokens": 21 }
        }),
    )
    .expect("explicit zero usage must decode");
    let term = AcpBackend::map_prompt_response_usage(explicit_zero.usage.unwrap())
        .terminal
        .unwrap();
    assert_eq!(term.input_tokens, Some(0));
    assert_eq!(term.output_tokens, Some(21));

    // Missing stopReason must still error.
    assert!(UsageAwarePromptResponse::from_json(
        "session/prompt",
        serde_json::json!({ "usage": { "totalTokens": 10 } }),
    )
    .is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn title_capability_advertised_with_rename_disabled_sends_nothing() {
    let rec = Recorder::new("agent-sess-TITLE-OFF");
    rec.advertise_title.store(true, Ordering::SeqCst);
    let backend = connect_recording_with(rec.clone(), AcpConfig::default()).await;
    let session = bkey("bridge TITLE/off");

    backend
        .ensure_session(&session)
        .await
        .expect("mint must succeed");
    assert!(rec.set_titles.lock().await.is_empty());
    assert!(rec.renames().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn unanswered_session_set_title_ends_at_its_bound_and_publishes_session() {
    let rec = Recorder::new("agent-sess-TITLE-HANG");
    rec.advertise_title.store(true, Ordering::SeqCst);
    rec.hang_set_title.store(true, Ordering::SeqCst);
    let (backend, trace) = connect_renaming(
        &rec,
        AcpConfig {
            rename_timeout: Duration::from_millis(40),
            ..Default::default()
        },
    )
    .await;
    let session = bkey("bridge TITLE/hang");

    let minted = tokio::time::timeout(Duration::from_secs(2), backend.ensure_session(&session))
        .await
        .expect("mint must not hang past rename_timeout")
        .expect("unanswered session/set_title must still publish session");
    assert_eq!(minted.0.as_ref(), "agent-sess-TITLE-HANG");
    assert_eq!(rec.set_titles.lock().await.len(), 1);
    assert!(rec.renames().await.is_empty());
    trace.assert_one("WARN", "acp.session_rename_unanswered");
}
