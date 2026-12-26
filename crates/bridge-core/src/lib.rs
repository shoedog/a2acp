//! bridge-core — domain core: Task/Session state machines, port traits, error model.

pub mod accounting;
pub mod accounting_backend;
pub mod attempt_activity;
pub mod attestation;
pub mod brief_lint;
pub mod catalog;
pub mod custody_capsule;
// 2B2b2b1's coverage planner is production-unwired until 2B2b2b2 binds its plan to the export.
#[cfg(unix)]
#[allow(dead_code)]
mod custody_coverage;
// 2B3a's shared fixture envelope: the test sealer and its mirror opener.
#[cfg(test)]
pub(crate) mod custody_envelope_fixture;
// The exporter's entry point is crate-private and, by design, production-unreachable: the capture
// capability has only a crate-private fixture constructor and the only sealer is the in-crate
// fixture. The wiring slice supplies the production mint and the Git route pin.
#[cfg(unix)]
#[allow(dead_code)]
mod custody_export;
// 2B2b1's coverage-payload frame is pure and compiles on every target. It is production-unwired
// until the 2B2b2 streaming producers consume it.
#[allow(dead_code)]
mod custody_frame;
#[cfg(unix)]
#[allow(dead_code)] // 2B2a is intentionally production-unwired until the exporter slice.
mod custody_git;
#[cfg(all(test, unix))]
mod custody_git_tests;
// 2B2b2a's descriptor-relative walker is production-unwired until 2B2b2b's class producers.
pub mod custody_inventory;
pub mod custody_inventory_collector;
// 2B2b2b2's mount-point census is production-unwired until the wiring slice mints a plan-backed
// capability.
#[cfg(unix)]
#[allow(dead_code)]
mod custody_mounts;
// 2B3a's capsule reader (restore phase V) is production-unwired until 2B3b consumes it.
#[cfg(all(unix, feature = "adr0041-custody-restore"))]
#[allow(dead_code)]
mod custody_restore;
pub mod custody_seal;
#[cfg(unix)]
#[allow(dead_code)]
mod custody_walk;
pub mod diagnostics;
pub mod domain;
pub mod error;
pub mod execution_policy;
pub mod failure_wire;
pub mod fallback_runtime;
pub mod fixed_grace_timer;
pub mod fs_custody;
pub mod governance;
pub mod graph;
pub mod handoff;
pub mod harvest;
pub mod ids;
#[cfg(unix)]
pub mod liveness;
pub mod mcp;
pub mod mechanical_impossibility;
#[cfg(unix)]
pub mod namespace_transaction;
pub mod no_progress_warning;
pub mod orch;
pub mod permission;
pub mod ports;
pub mod preparation_flight;
#[cfg(unix)]
pub mod process;
pub mod profile;
pub mod provider;
#[cfg(unix)]
pub mod reaper;
#[cfg(unix)]
pub mod remote_request_flight;
pub mod resource_flight;
pub mod retained_resource_flight;
pub mod routing;
#[cfg(unix)]
pub mod run_identity;
pub mod run_spec;
pub mod sandbox;
pub mod session;
pub mod session_cwd;
pub mod session_fingerprint;
pub mod task;
pub mod task_spec;
pub mod task_store;
pub mod terminal_evidence;
pub mod translator;
// Per-turn activity liveness: the silence and work cutoffs, and the heartbeat board clients read.
pub mod turn_liveness;
pub mod workflow_history;

pub use profile::{rust_profile, CacheBinding, CacheCtx, LanguageProfile};
pub use session_cwd::SessionCwd;

pub mod platform_state;

pub mod control_command;

pub mod provider_poll;
