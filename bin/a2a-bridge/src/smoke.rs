//! One explicitly acknowledged, bounded, billable fixed-prompt probe (R2c).
//!
//! This is deliberately not built on the workflow runner: one CLI invocation owns one registry
//! resolution, one session configuration, and one prompt. There is no retry or alternate target.

use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bridge_core::accounting::{AccountingV1, PreparedUsageAttemptV1, UsageAttributionV1};
use bridge_core::catalog::{is_blocked_model_id, AgentCaps};
use bridge_core::diagnostics::{
    diagnostic_timestamp_ms, DiagnosticFailureClass, DiagnosticPhase, DiagnosticRedactor,
    FailureDiagnostic, FailureDiagnosticInput, FailureDisposition, InMemoryDiagnosticObserver,
    RedactedDiagnosticId,
};
use bridge_core::domain::{
    effective_config, AgentKind, AgentOverride, EffectiveConfig, Effort, Part, PermissionDecision,
    PermissionRequest, SessionContext, SessionSpec,
};
use bridge_core::error::BridgeError;
use bridge_core::ids::{AgentId, SessionId};
use bridge_core::orch::{OrchEventKind, UsageSnapshot};
use bridge_core::ports::{
    AgentBackend, AgentRegistry, BackendCleanupDispositionV1, BackendObservers, PolicyEngine,
    Resolved, RichEventSink, Update,
};
use bridge_core::workflow_history::WorkflowHistoryStore;
use bridge_core::SessionCwd;
use bridge_registry::registry::Registry;
use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;

use crate::{
    doctor, epoch_secs, make_spawn_fn, recover_orphans, run_guard_runtimes, BoxError, RunEndGuard,
    SMOKE_USAGE,
};

pub(crate) const FIXED_PROMPT: &str = "Reply exactly PONG. Do not use tools.";
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 900;
const CLEANUP_TIMEOUT_SECS: u64 = 10;
const MAX_CAPTURED_TEXT_BYTES: usize = 1024;
const MAX_OUTPUT_PREVIEW_BYTES: usize = 512;
const MAX_RAW_PREVIEW_CAPTURE_BYTES: usize = 4096;
const DIAGNOSTIC_CAPACITY: usize = 128;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
// Shared with `compatibility` so plan-time pinning and smoke-time rechecks agree
// (release keeps the production cap; debug/test binaries are unstripped and larger).
// A stale 256 MiB copy here made the guarded-smoke executable recheck fail its
// bounded read in hermetic verify and misreport `smoke.fallback_executable_drift`.
use crate::compatibility::MAX_EXECUTABLE_BYTES;
const MAX_ARTIFACT_TEXT_BYTES: usize = 16 * 1024;
const MAX_CATALOG_ENTRIES: usize = 128;
const MAX_CATALOG_VALUE_BYTES: usize = 256;
const MAX_CATALOG_TOTAL_BYTES: usize = 64 * 1024;

#[cfg(test)]
tokio::task_local! {
    static TEST_WORKFLOW_OBSERVER: Arc<dyn bridge_core::ports::Observer>;
}

#[cfg(test)]
tokio::task_local! {
    static TEST_RESOLVED_BACKEND: Arc<dyn AgentBackend>;
    static TEST_ACCOUNTING_CLOCK: bridge_core::task_store::PersistenceClock;
}

fn smoke_resolved_backend(default: Arc<dyn AgentBackend>) -> Arc<dyn AgentBackend> {
    #[cfg(test)]
    if let Ok(backend) = TEST_RESOLVED_BACKEND.try_with(Arc::clone) {
        return backend;
    }
    default
}

fn smoke_workflow_observer() -> Arc<dyn bridge_core::ports::Observer> {
    #[cfg(test)]
    if let Ok(observer) = TEST_WORKFLOW_OBSERVER.try_with(Arc::clone) {
        return observer;
    }

    Arc::new(bridge_observ::NoopObserver)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FallbackSmokeGuard {
    expected_config_sha256: String,
    expected_executable_sha256: String,
    expected_session_cwd: SessionCwd,
    expected_session_cwd_identity: crate::local_file::DirectoryIdentity,
    expected_source_mount: SessionCwd,
    expected_source_mount_identity: crate::local_file::DirectoryIdentity,
    source_agent: AgentId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SmokeArgs {
    agent: AgentId,
    config: PathBuf,
    model: Option<String>,
    effort: Option<Effort>,
    mode: Option<String>,
    session_cwd: Option<PathBuf>,
    timeout_secs: u64,
    include_redacted_stderr: bool,
    include_redacted_output_preview: bool,
    out: Option<PathBuf>,
    fallback_guard: Option<FallbackSmokeGuard>,
    internal_compat_executable_fd: Option<i32>,
    internal_compat_scratch_fd: Option<i32>,
}

fn parse_args(args: &[String]) -> Result<SmokeArgs, BoxError> {
    // The acknowledgement barrier wins before any path lookup or config/registry work. Help is handled
    // by the caller and is the sole non-billable exception.
    if !args.iter().any(|arg| arg == "--acknowledge-billable") {
        return Err(format!(
            "smoke: refusing a potentially billable turn without --acknowledge-billable\n{SMOKE_USAGE}"
        )
        .into());
    }

    let mut agent = None;
    let mut config = None;
    let mut model = None;
    let mut effort = None;
    let mut mode = None;
    let mut session_cwd = None;
    let mut timeout_secs = None;
    let mut include_redacted_stderr = false;
    let mut include_redacted_output_preview = false;
    let mut out = None;
    let mut expected_config_sha256 = None;
    let mut expected_executable_sha256 = None;
    let mut expected_session_cwd = None;
    let mut expected_session_cwd_device = None;
    let mut expected_session_cwd_inode = None;
    let mut expected_session_cwd_object_sha256 = None;
    let mut expected_source_mount = None;
    let mut expected_source_mount_device = None;
    let mut expected_source_mount_inode = None;
    let mut expected_source_mount_object_sha256 = None;
    let mut fallback_source_agent = None;
    let mut require_host_fallback_eligible = false;
    let mut internal_compat_executable_fd = None;
    let mut internal_compat_scratch_fd = None;
    let mut acknowledged = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let value = |it: &mut std::slice::Iter<'_, String>, flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("smoke: {flag} requires a value"))
        };
        match arg.as_str() {
            "--acknowledge-billable" if acknowledged => {
                return Err("smoke: duplicate --acknowledge-billable".into());
            }
            "--acknowledge-billable" => acknowledged = true,
            "--include-redacted-stderr" if include_redacted_stderr => {
                return Err("smoke: duplicate --include-redacted-stderr".into());
            }
            "--include-redacted-stderr" => include_redacted_stderr = true,
            "--include-redacted-output-preview" if include_redacted_output_preview => {
                return Err("smoke: duplicate --include-redacted-output-preview".into());
            }
            "--include-redacted-output-preview" => include_redacted_output_preview = true,
            "--agent" if agent.is_some() => return Err("smoke: duplicate --agent".into()),
            "--agent" => agent = Some(value(&mut it, "--agent")?),
            "--config" if config.is_some() => return Err("smoke: duplicate --config".into()),
            "--config" => config = Some(PathBuf::from(value(&mut it, "--config")?)),
            "--model" if model.is_some() => return Err("smoke: duplicate --model".into()),
            "--model" => model = Some(value(&mut it, "--model")?),
            "--effort" if effort.is_some() => return Err("smoke: duplicate --effort".into()),
            "--effort" => effort = Some(value(&mut it, "--effort")?),
            "--mode" if mode.is_some() => return Err("smoke: duplicate --mode".into()),
            "--mode" => mode = Some(value(&mut it, "--mode")?),
            "--session-cwd" if session_cwd.is_some() => {
                return Err("smoke: duplicate --session-cwd".into());
            }
            "--session-cwd" => {
                session_cwd = Some(PathBuf::from(value(&mut it, "--session-cwd")?));
            }
            "--timeout-secs" if timeout_secs.is_some() => {
                return Err("smoke: duplicate --timeout-secs".into());
            }
            "--timeout-secs" => timeout_secs = Some(value(&mut it, "--timeout-secs")?),
            "--out" if out.is_some() => return Err("smoke: duplicate --out".into()),
            "--out" => out = Some(PathBuf::from(value(&mut it, "--out")?)),
            "--expected-config-sha256" if expected_config_sha256.is_some() => {
                return Err("smoke: duplicate --expected-config-sha256".into());
            }
            "--expected-config-sha256" => {
                expected_config_sha256 = Some(value(&mut it, "--expected-config-sha256")?);
            }
            "--expected-executable-sha256" if expected_executable_sha256.is_some() => {
                return Err("smoke: duplicate --expected-executable-sha256".into());
            }
            "--expected-executable-sha256" => {
                expected_executable_sha256 = Some(value(&mut it, "--expected-executable-sha256")?);
            }
            "--expected-session-cwd" if expected_session_cwd.is_some() => {
                return Err("smoke: duplicate --expected-session-cwd".into());
            }
            "--expected-session-cwd" => {
                expected_session_cwd = Some(value(&mut it, "--expected-session-cwd")?);
            }
            "--expected-session-cwd-device" if expected_session_cwd_device.is_some() => {
                return Err("smoke: duplicate --expected-session-cwd-device".into());
            }
            "--expected-session-cwd-device" => {
                expected_session_cwd_device =
                    Some(value(&mut it, "--expected-session-cwd-device")?);
            }
            "--expected-session-cwd-inode" if expected_session_cwd_inode.is_some() => {
                return Err("smoke: duplicate --expected-session-cwd-inode".into());
            }
            "--expected-session-cwd-inode" => {
                expected_session_cwd_inode = Some(value(&mut it, "--expected-session-cwd-inode")?);
            }
            "--expected-session-cwd-object-sha256"
                if expected_session_cwd_object_sha256.is_some() =>
            {
                return Err("smoke: duplicate --expected-session-cwd-object-sha256".into());
            }
            "--expected-session-cwd-object-sha256" => {
                expected_session_cwd_object_sha256 =
                    Some(value(&mut it, "--expected-session-cwd-object-sha256")?);
            }
            "--expected-source-mount" if expected_source_mount.is_some() => {
                return Err("smoke: duplicate --expected-source-mount".into());
            }
            "--expected-source-mount" => {
                expected_source_mount = Some(value(&mut it, "--expected-source-mount")?);
            }
            "--expected-source-mount-device" if expected_source_mount_device.is_some() => {
                return Err("smoke: duplicate --expected-source-mount-device".into());
            }
            "--expected-source-mount-device" => {
                expected_source_mount_device =
                    Some(value(&mut it, "--expected-source-mount-device")?);
            }
            "--expected-source-mount-inode" if expected_source_mount_inode.is_some() => {
                return Err("smoke: duplicate --expected-source-mount-inode".into());
            }
            "--expected-source-mount-inode" => {
                expected_source_mount_inode =
                    Some(value(&mut it, "--expected-source-mount-inode")?);
            }
            "--expected-source-mount-object-sha256"
                if expected_source_mount_object_sha256.is_some() =>
            {
                return Err("smoke: duplicate --expected-source-mount-object-sha256".into());
            }
            "--expected-source-mount-object-sha256" => {
                expected_source_mount_object_sha256 =
                    Some(value(&mut it, "--expected-source-mount-object-sha256")?);
            }
            "--fallback-source-agent" if fallback_source_agent.is_some() => {
                return Err("smoke: duplicate --fallback-source-agent".into());
            }
            "--fallback-source-agent" => {
                fallback_source_agent = Some(value(&mut it, "--fallback-source-agent")?);
            }
            "--require-host-fallback-eligible" if require_host_fallback_eligible => {
                return Err("smoke: duplicate --require-host-fallback-eligible".into());
            }
            "--require-host-fallback-eligible" => require_host_fallback_eligible = true,
            "--internal-compat-executable-fd" if internal_compat_executable_fd.is_some() => {
                return Err("smoke: duplicate --internal-compat-executable-fd".into());
            }
            "--internal-compat-executable-fd" => {
                internal_compat_executable_fd =
                    Some(value(&mut it, "--internal-compat-executable-fd")?);
            }
            "--internal-compat-scratch-fd" if internal_compat_scratch_fd.is_some() => {
                return Err("smoke: duplicate --internal-compat-scratch-fd".into());
            }
            "--internal-compat-scratch-fd" => {
                internal_compat_scratch_fd = Some(value(&mut it, "--internal-compat-scratch-fd")?);
            }
            other => {
                return Err(format!("smoke: unknown argument {other:?}\n{SMOKE_USAGE}").into());
            }
        }
    }

    if !acknowledged {
        return Err(format!(
            "smoke: refusing a potentially billable turn without --acknowledge-billable\n{SMOKE_USAGE}"
        )
        .into());
    }

    let agent = validate_raw_id("--agent", agent.ok_or("smoke: --agent is required")?)?;
    let agent = AgentId::parse(agent).map_err(|_| "smoke: --agent must be non-empty")?;
    let config = config.ok_or("smoke: --config is required")?;
    if config.as_os_str().is_empty() {
        return Err("smoke: --config must be non-empty".into());
    }

    let model = model
        .map(|raw| validate_raw_id("--model", raw))
        .transpose()?;
    if model.as_deref().is_some_and(is_blocked_model_id) {
        return Err("smoke: --model names a bridge-blocked model id".into());
    }
    let effort = effort
        .map(|raw| Effort::from_str(&raw).map_err(|error| format!("smoke: {error}")))
        .transpose()?;
    let mode = mode.map(|raw| validate_raw_id("--mode", raw)).transpose()?;

    let timeout_secs = timeout_secs
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|_| "smoke: --timeout-secs must be an integer in 1..=900".to_string())
        })
        .transpose()?
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err("smoke: --timeout-secs must be in 1..=900".into());
    }

    if out.as_deref() == Some(Path::new("-")) {
        return Err("smoke: --out requires an explicit file path, not '-'".into());
    }
    if out.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
        return Err("smoke: --out requires a non-empty file path".into());
    }
    if session_cwd
        .as_ref()
        .is_some_and(|path| path.as_os_str().is_empty())
    {
        return Err("smoke: --session-cwd requires a non-empty directory path".into());
    }

    let parse_internal_fd = |raw: Option<String>, flag: &str| -> Result<Option<i32>, BoxError> {
        raw.map(|raw| {
            raw.parse::<i32>().ok().filter(|fd| *fd > 2).ok_or_else(|| {
                format!("smoke: {flag} must be an integer greater than stderr").into()
            })
        })
        .transpose()
    };
    let internal_compat_executable_fd = parse_internal_fd(
        internal_compat_executable_fd,
        "--internal-compat-executable-fd",
    )?;
    let internal_compat_scratch_fd =
        parse_internal_fd(internal_compat_scratch_fd, "--internal-compat-scratch-fd")?;
    if internal_compat_executable_fd.is_some() != internal_compat_scratch_fd.is_some() {
        return Err(
            "smoke: internal compatibility descriptor flags must be supplied together".into(),
        );
    }
    #[cfg(not(target_os = "linux"))]
    if internal_compat_executable_fd.is_some() {
        return Err("smoke: internal compatibility descriptors are supported only on Linux".into());
    }

    let guard_count = usize::from(expected_config_sha256.is_some())
        + usize::from(expected_executable_sha256.is_some())
        + usize::from(expected_session_cwd.is_some())
        + usize::from(expected_session_cwd_device.is_some())
        + usize::from(expected_session_cwd_inode.is_some())
        + usize::from(expected_session_cwd_object_sha256.is_some())
        + usize::from(expected_source_mount.is_some())
        + usize::from(expected_source_mount_device.is_some())
        + usize::from(expected_source_mount_inode.is_some())
        + usize::from(expected_source_mount_object_sha256.is_some())
        + usize::from(fallback_source_agent.is_some())
        + usize::from(require_host_fallback_eligible);
    let fallback_guard = match guard_count {
        0 => None,
        12 if session_cwd.is_some() => {
            let expected_config_sha256 = expected_config_sha256.expect("counted above");
            let expected_executable_sha256 = expected_executable_sha256.expect("counted above");
            let expected_session_cwd_object_sha256 =
                expected_session_cwd_object_sha256.expect("counted above");
            let expected_source_mount_object_sha256 =
                expected_source_mount_object_sha256.expect("counted above");
            if !crate::local_file::valid_sha256(&expected_config_sha256)
                || !crate::local_file::valid_sha256(&expected_executable_sha256)
                || !crate::local_file::valid_sha256(&expected_session_cwd_object_sha256)
                || !crate::local_file::valid_sha256(&expected_source_mount_object_sha256)
            {
                return Err(
                    "smoke: fallback guard digests and object fingerprints must be 64 hexadecimal characters"
                        .into(),
                );
            }
            let source = validate_raw_id(
                "--fallback-source-agent",
                fallback_source_agent.expect("counted above"),
            )?;
            let expected_session_cwd =
                SessionCwd::parse(&expected_session_cwd.expect("counted above"))
                    .map_err(|_| "smoke: invalid --expected-session-cwd")?;
            let expected_session_cwd_device = expected_session_cwd_device
                .expect("counted above")
                .parse::<u64>()
                .map_err(|_| "smoke: invalid --expected-session-cwd-device")?;
            let expected_session_cwd_inode = expected_session_cwd_inode
                .expect("counted above")
                .parse::<u64>()
                .map_err(|_| "smoke: invalid --expected-session-cwd-inode")?;
            let expected_source_mount =
                SessionCwd::parse(&expected_source_mount.expect("counted above"))
                    .map_err(|_| "smoke: invalid --expected-source-mount")?;
            let expected_source_mount_device = expected_source_mount_device
                .expect("counted above")
                .parse::<u64>()
                .map_err(|_| "smoke: invalid --expected-source-mount-device")?;
            let expected_source_mount_inode = expected_source_mount_inode
                .expect("counted above")
                .parse::<u64>()
                .map_err(|_| "smoke: invalid --expected-source-mount-inode")?;
            Some(FallbackSmokeGuard {
                expected_config_sha256: expected_config_sha256.to_ascii_lowercase(),
                expected_executable_sha256: expected_executable_sha256.to_ascii_lowercase(),
                expected_session_cwd,
                expected_session_cwd_identity: crate::local_file::DirectoryIdentity {
                    device: expected_session_cwd_device,
                    inode: expected_session_cwd_inode,
                    object_sha256: expected_session_cwd_object_sha256.to_ascii_lowercase(),
                },
                expected_source_mount,
                expected_source_mount_identity: crate::local_file::DirectoryIdentity {
                    device: expected_source_mount_device,
                    inode: expected_source_mount_inode,
                    object_sha256: expected_source_mount_object_sha256.to_ascii_lowercase(),
                },
                source_agent: AgentId::parse(source)
                    .map_err(|_| "smoke: invalid --fallback-source-agent")?,
            })
        }
        12 => return Err("smoke: fallback guard requires --session-cwd".into()),
        _ => {
            return Err(
                "smoke: fallback guard flags must be supplied together as a closed set".into(),
            )
        }
    };

    Ok(SmokeArgs {
        agent,
        config,
        model,
        effort,
        mode,
        session_cwd,
        timeout_secs,
        include_redacted_stderr,
        include_redacted_output_preview,
        out,
        fallback_guard,
        internal_compat_executable_fd,
        internal_compat_scratch_fd,
    })
}

fn validate_raw_id(flag: &str, raw: String) -> Result<String, String> {
    if raw.is_empty() || raw.trim() != raw || raw.contains('\0') {
        return Err(format!("smoke: {flag} must be a non-empty, unpadded id"));
    }
    Ok(raw)
}

#[derive(Serialize)]
struct SmokeArtifactV2 {
    schema_version: u16,
    success: bool,
    bridge: BridgeIdentity,
    attempt: AttemptRecord,
    request: RequestRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<TargetRecord>,
    session: SessionRecord,
    turn: TurnRecord,
    diagnostics: DiagnosticsRecord,
    cleanup: CleanupRecord,
}

#[derive(Serialize)]
struct BridgeIdentity {
    package_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_commit: Option<&'static str>,
}

#[derive(Serialize)]
struct AttemptRecord {
    id: String,
    execution_id: bridge_core::ids::ExecutionId,
    attempt_id: bridge_core::ids::AttemptId,
    timeout_secs: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    timed_out: bool,
    prompt_may_have_been_accepted: bool,
}

#[derive(Serialize)]
struct RequestRecord {
    agent: String,
    requested_config_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    canonical_config_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_guard: Option<FallbackGuardRecord>,
}

#[derive(Serialize)]
struct FallbackGuardRecord {
    expected_config_sha256: String,
    expected_executable_sha256: String,
    expected_session_cwd: String,
    expected_session_cwd_device: u64,
    expected_session_cwd_inode: u64,
    expected_session_cwd_object_sha256: String,
    expected_source_mount: String,
    expected_source_mount_device: u64,
    expected_source_mount_inode: u64,
    expected_source_mount_object_sha256: String,
    source_agent: String,
    require_host_fallback_eligible: bool,
}

#[derive(Serialize)]
struct TargetRecord {
    execution_mode: &'static str,
    provenance: Vec<doctor::CheckResult>,
    authentication: AuthenticationRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_catalog: Option<ModelCatalogRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ModelCatalogRecord {
    Available {
        #[serde(skip_serializing_if = "Option::is_none")]
        current_model: Option<String>,
        models: Vec<String>,
        model_configurable: bool,
        effort_levels: Vec<String>,
        modes: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_mode: Option<String>,
    },
    Rejected {
        code: &'static str,
    },
}

fn catalog_value_is_safe(
    value: &str,
    redactor: &DiagnosticRedactor,
    total_bytes: &mut usize,
) -> bool {
    if value.is_empty()
        || value.trim() != value
        || value.len() > MAX_CATALOG_VALUE_BYTES
        || value.chars().any(char::is_control)
        || crate::compatibility::looks_like_secret(value)
        || redactor.sanitize_stderr_line(value, MAX_CATALOG_VALUE_BYTES) != value
    {
        return false;
    }
    let Some(total) = total_bytes.checked_add(value.len()) else {
        return false;
    };
    if total > MAX_CATALOG_TOTAL_BYTES {
        return false;
    }
    *total_bytes = total;
    true
}

fn model_catalog_record(
    catalog: Option<AgentCaps>,
    redactor: &DiagnosticRedactor,
) -> ModelCatalogRecord {
    let rejected = || ModelCatalogRecord::Rejected {
        code: "catalog_unavailable",
    };
    let Some(catalog) = catalog else {
        return rejected();
    };
    let entry_count = catalog
        .models
        .len()
        .saturating_add(catalog.effort_levels.len())
        .saturating_add(catalog.modes.len());
    if entry_count > MAX_CATALOG_ENTRIES
        || catalog.model_configurable && catalog.models.is_empty()
        || catalog
            .current_model
            .as_ref()
            .is_some_and(|current| !catalog.models.contains(current))
        || catalog
            .current_mode
            .as_ref()
            .is_some_and(|current| !catalog.modes.contains(current))
    {
        return rejected();
    }
    let mut total_bytes = 0usize;
    let values = catalog
        .current_model
        .iter()
        .chain(catalog.models.iter())
        .chain(catalog.effort_levels.iter())
        .chain(catalog.modes.iter())
        .chain(catalog.current_mode.iter());
    if !values
        .into_iter()
        .all(|value| catalog_value_is_safe(value, redactor, &mut total_bytes))
    {
        return rejected();
    }
    ModelCatalogRecord::Available {
        current_model: catalog.current_model,
        models: catalog.models,
        model_configurable: catalog.model_configurable,
        effort_levels: catalog.effort_levels,
        modes: catalog.modes,
        current_mode: catalog.current_mode,
    }
}

#[derive(Serialize)]
#[serde(tag = "path", rename_all = "snake_case")]
enum AuthenticationRecord {
    ApiKeyEnv {
        name: RedactedDiagnosticId,
        present: bool,
    },
    PreAuthenticated,
    ConfiguredMethod {
        method: RedactedDiagnosticId,
    },
    Automatic,
    NotApplicable,
}

#[derive(Serialize)]
struct SessionRecord {
    id: String,
    configure_calls: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective_request: Option<EffectiveConfigRecord>,
}

#[derive(Serialize)]
struct EffectiveConfigRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
}

#[derive(Serialize)]
struct TurnRecord {
    prompt: &'static str,
    prompt_calls: u8,
    terminal_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_reason: Option<&'static str>,
    exact_pong: bool,
    text_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_chunk_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_answer_chunk_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contains_pong: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    redacted_output_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_preview_redaction: Option<&'static str>,
    #[serde(skip)]
    raw_output_preview: Option<String>,
    #[serde(skip)]
    raw_output_preview_truncated: bool,
    tool_event_count: u64,
    permission_update_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<SmokeUsage>,
}

impl Default for TurnRecord {
    fn default() -> Self {
        Self {
            prompt: FIXED_PROMPT,
            prompt_calls: 0,
            terminal_state: "not_started",
            stop_reason: None,
            exact_pong: false,
            text_bytes: 0,
            text_chunk_count: None,
            final_answer_chunk_count: None,
            contains_pong: None,
            redacted_output_preview: None,
            output_preview_redaction: None,
            raw_output_preview: None,
            raw_output_preview_truncated: false,
            tool_event_count: 0,
            permission_update_count: 0,
            usage: None,
        }
    }
}

#[derive(Serialize)]
struct SmokeUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<SmokeCost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_rejected: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal: Option<bridge_core::orch::TerminalUsage>,
    at_ms: i64,
}

#[derive(Serialize)]
struct SmokeCost {
    amount: f64,
    currency: String,
}

#[derive(Serialize)]
struct DiagnosticsRecord {
    lifecycle: Vec<Value>,
    dropped_events: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Value>,
    stderr_text: &'static str,
}

#[derive(Serialize)]
struct CleanupRecord {
    grace_timeout_secs: u64,
    cancel: &'static str,
    release: &'static str,
    retire: &'static str,
    run_scoped_backstop: &'static str,
}

struct CleanupOutcome {
    record: CleanupRecord,
    error: Option<BridgeError>,
}

impl Default for CleanupRecord {
    fn default() -> Self {
        Self {
            grace_timeout_secs: CLEANUP_TIMEOUT_SECS,
            cancel: "not_needed",
            release: "not_needed",
            retire: "not_needed",
            run_scoped_backstop: "not_needed",
        }
    }
}

impl CleanupRecord {
    fn ordinary_pre_spawn_failure() -> Self {
        Self {
            run_scoped_backstop: "invoked_best_effort",
            ..Self::default()
        }
    }
}

pub(crate) fn ordinary_pre_spawn_cleanup_wire_value() -> Value {
    serde_json::to_value(CleanupRecord::ordinary_pre_spawn_failure())
        .expect("the fixed smoke cleanup record is serializable")
}

type SmokeHistoryGuard = bridge_coordinator::DirectAttemptHandle;

fn cleanup_disposition(record: &CleanupRecord) -> &'static str {
    let steps = [record.cancel, record.release, record.retire];
    if steps
        .iter()
        .any(|step| matches!(*step, "failed" | "timed_out"))
    {
        return "failed";
    }
    if steps.iter().all(|step| *step == "not_needed") && record.run_scoped_backstop == "not_needed"
    {
        return "not_needed";
    }
    if record.run_scoped_backstop != "not_needed" {
        return "unknown";
    }
    if steps
        .iter()
        .all(|step| matches!(*step, "completed" | "not_needed"))
    {
        "complete"
    } else {
        "unknown"
    }
}

async fn finalize_smoke_with_history(
    mut history: SmokeHistoryGuard,
    mut state: ArtifactState,
    include_redacted_stderr: bool,
) -> SmokeArtifactV2 {
    let cleanup_disposition = cleanup_disposition(&state.artifact.cleanup);
    if let Err(error) = history
        .finish_with_completeness(
            "failed",
            "pre_effect_refusal",
            true,
            cleanup_disposition,
            false,
        )
        .await
    {
        state.artifact.success = false;
        let accepted = state.artifact.attempt.prompt_may_have_been_accepted;
        if state.failure.is_none() {
            state.fail_static(
                DiagnosticPhase::Teardown,
                DiagnosticFailureClass::Persistence,
                "smoke.durable_evidence_unavailable",
                "Smoke terminal evidence could not be persisted",
                accepted,
            );
        }
        tracing::warn!(
            reason = error.client_message(),
            "smoke terminal evidence unavailable"
        );
    }
    state.finalize(include_redacted_stderr).await
}

struct ArtifactState {
    accounting: Option<PreparedUsageAttemptV1>,
    artifact: SmokeArtifactV2,
    failure: Option<FailureDiagnostic>,
    observer: Arc<InMemoryDiagnosticObserver>,
}

impl ArtifactState {
    fn new(args: &SmokeArgs) -> Self {
        let now = diagnostic_timestamp_ms();
        let id = format!(
            "smoke-{}-{}",
            std::process::id(),
            crate::implement::nonce(8)
        );
        let identity = bridge_core::ids::AttemptIdentity::initial()
            .expect("operating-system secure randomness is available");
        Self {
            artifact: SmokeArtifactV2 {
                schema_version: 2,
                success: false,
                bridge: BridgeIdentity {
                    package_version: env!("CARGO_PKG_VERSION"),
                    git_commit: build_git_commit(),
                },
                attempt: AttemptRecord {
                    id: id.clone(),
                    execution_id: identity.execution_id,
                    attempt_id: identity.attempt_id,
                    timeout_secs: args.timeout_secs,
                    started_at_ms: now,
                    ended_at_ms: now,
                    timed_out: false,
                    prompt_may_have_been_accepted: false,
                },
                request: RequestRecord {
                    agent: args.agent.as_str().to_owned(),
                    requested_config_path: args.config.to_string_lossy().into_owned(),
                    canonical_config_path: None,
                    config_sha256: None,
                    model: args.model.clone(),
                    effort: args.effort.as_ref().map(crate::effort_to_string),
                    mode: args.mode.clone(),
                    session_cwd: None,
                    fallback_guard: args
                        .fallback_guard
                        .as_ref()
                        .map(|guard| FallbackGuardRecord {
                            expected_config_sha256: guard.expected_config_sha256.clone(),
                            expected_executable_sha256: guard.expected_executable_sha256.clone(),
                            expected_session_cwd: guard.expected_session_cwd.as_str().to_owned(),
                            expected_session_cwd_device: guard.expected_session_cwd_identity.device,
                            expected_session_cwd_inode: guard.expected_session_cwd_identity.inode,
                            expected_session_cwd_object_sha256: guard
                                .expected_session_cwd_identity
                                .object_sha256
                                .clone(),
                            expected_source_mount: guard.expected_source_mount.as_str().to_owned(),
                            expected_source_mount_device: guard
                                .expected_source_mount_identity
                                .device,
                            expected_source_mount_inode: guard.expected_source_mount_identity.inode,
                            expected_source_mount_object_sha256: guard
                                .expected_source_mount_identity
                                .object_sha256
                                .clone(),
                            source_agent: guard.source_agent.as_str().to_owned(),
                            require_host_fallback_eligible: true,
                        }),
                },
                target: None,
                session: SessionRecord {
                    id,
                    configure_calls: 0,
                    effective_request: None,
                },
                turn: TurnRecord::default(),
                diagnostics: DiagnosticsRecord {
                    lifecycle: Vec::new(),
                    dropped_events: 0,
                    failure: None,
                    stderr_text: if args.include_redacted_stderr {
                        "best_effort"
                    } else {
                        "excluded"
                    },
                },
                cleanup: CleanupRecord::default(),
            },
            accounting: None,
            failure: None,
            observer: Arc::new(
                InMemoryDiagnosticObserver::new(DIAGNOSTIC_CAPACITY)
                    .expect("positive smoke diagnostic capacity")
                    .with_redacted_stderr(args.include_redacted_stderr),
            ),
        }
    }

    fn fail_static(
        &mut self,
        phase: DiagnosticPhase,
        class: DiagnosticFailureClass,
        code: &'static str,
        summary: &'static str,
        accepted: bool,
    ) {
        self.fail_static_with_causes(phase, class, code, summary, Vec::new(), accepted);
    }

    fn fail_static_with_causes(
        &mut self,
        phase: DiagnosticPhase,
        class: DiagnosticFailureClass,
        code: &'static str,
        summary: &'static str,
        causes: Vec<String>,
        accepted: bool,
    ) {
        self.failure = Some(static_failure_with_causes(
            phase,
            last_completed_for_smoke_failure(phase, accepted),
            class,
            code,
            summary,
            causes,
            accepted,
        ));
        self.artifact.attempt.prompt_may_have_been_accepted = accepted;
    }

    fn fail_deadline_timeout(&mut self, context: DeadlineTimeoutContext) {
        self.failure = Some(static_failure_with_context(
            context.failed_phase,
            context.last_completed_phase,
            DiagnosticFailureClass::Timeout,
            "smoke.timeout",
            "Agent turn timed out",
            context.prompt_may_have_been_accepted,
        ));
        self.artifact.attempt.prompt_may_have_been_accepted = context.prompt_may_have_been_accepted;
    }

    fn fail_error(&mut self, error: &BridgeError, fallback_phase: DiagnosticPhase, accepted: bool) {
        if let BridgeError::AgentFailure { diagnostic } = error {
            self.artifact.attempt.prompt_may_have_been_accepted |=
                diagnostic.prompt_may_have_been_accepted();
            self.failure = Some((**diagnostic).clone());
            return;
        }
        let (class, code, summary) = safe_error_category(error);
        self.fail_static(fallback_phase, class, code, summary, accepted);
    }

    fn fail_turn_error(
        &mut self,
        error: &BridgeError,
        fallback_phase: DiagnosticPhase,
        accepted: bool,
    ) {
        if !matches!(error, BridgeError::FrameError) {
            self.fail_error(error, fallback_phase, accepted);
            return;
        }
        let (class, code, summary) = if self.artifact.turn.tool_event_count > 0 {
            (
                DiagnosticFailureClass::Protocol,
                "smoke.tool_attempt",
                "Agent attempted to use a tool during smoke",
            )
        } else if self.artifact.turn.permission_update_count > 0 {
            (
                DiagnosticFailureClass::Protocol,
                "smoke.permission_update",
                "Agent requested permission during smoke",
            )
        } else {
            match self.artifact.turn.terminal_state {
                "cancelled" => (
                    DiagnosticFailureClass::Canceled,
                    "smoke.cancelled",
                    "Smoke turn was canceled",
                ),
                "eof_without_terminal" => (
                    DiagnosticFailureClass::Protocol,
                    "smoke.missing_terminal",
                    "Agent stream ended without terminal evidence",
                ),
                "non_success_terminal" => (
                    DiagnosticFailureClass::Protocol,
                    "smoke.non_success_terminal",
                    "Agent returned a non-success terminal reason",
                ),
                "completed" => (
                    DiagnosticFailureClass::Protocol,
                    "smoke.not_exact_pong",
                    "Agent terminal output did not match the fixed smoke response",
                ),
                _ => (
                    DiagnosticFailureClass::Protocol,
                    "smoke.terminal_contract",
                    "Agent response did not satisfy the smoke terminal contract",
                ),
            }
        };
        self.fail_static(fallback_phase, class, code, summary, accepted);
    }

    async fn finalize(mut self, include_stderr: bool) -> SmokeArtifactV2 {
        if let Some(attempt) = self.accounting.take() {
            if let Err(error) = attempt.preparation_failed().await {
                tracing::warn!(
                    reason = error.client_message(),
                    "smoke accounting settlement unavailable"
                );
                if self.failure.is_none() {
                    self.fail_static(
                        DiagnosticPhase::Teardown,
                        DiagnosticFailureClass::Persistence,
                        "smoke.durable_evidence_unavailable",
                        "Smoke accounting preparation refusal could not be persisted",
                        false,
                    );
                }
            }
        }
        self.artifact.attempt.ended_at_ms = diagnostic_timestamp_ms();
        let events = self.observer.snapshot().await;
        self.artifact.diagnostics.dropped_events = self.observer.dropped_count().await;
        self.artifact.diagnostics.lifecycle = events
            .iter()
            .filter_map(|event| serde_json::to_value(event).ok())
            .map(|mut value| {
                if !include_stderr {
                    strip_stderr_text(&mut value);
                }
                value
            })
            .collect();
        self.artifact.diagnostics.failure = self.failure.as_ref().and_then(|failure| {
            let mut value = serde_json::to_value(failure).ok()?;
            if !include_stderr {
                strip_stderr_text(&mut value);
            }
            Some(value)
        });
        self.artifact
    }
}

fn build_git_commit() -> Option<&'static str> {
    option_env!("VERGEN_GIT_SHA")
        .or(option_env!("A2A_BRIDGE_GIT_SHA"))
        .filter(|value| !value.is_empty())
}

fn last_completed_for_smoke_failure(
    phase: DiagnosticPhase,
    accepted: bool,
) -> Option<DiagnosticPhase> {
    if !accepted {
        return None;
    }
    match phase {
        DiagnosticPhase::PromptStart => Some(DiagnosticPhase::ConfigApply),
        DiagnosticPhase::PromptStream => Some(DiagnosticPhase::PromptStart),
        DiagnosticPhase::PromptFinish => Some(DiagnosticPhase::PromptStream),
        DiagnosticPhase::Teardown => Some(DiagnosticPhase::PromptFinish),
        _ => None,
    }
}

fn static_failure(
    phase: DiagnosticPhase,
    class: DiagnosticFailureClass,
    code: &'static str,
    summary: &'static str,
    accepted: bool,
) -> FailureDiagnostic {
    static_failure_with_context(
        phase,
        last_completed_for_smoke_failure(phase, accepted),
        class,
        code,
        summary,
        accepted,
    )
}

fn static_failure_with_context(
    phase: DiagnosticPhase,
    last_completed_phase: Option<DiagnosticPhase>,
    class: DiagnosticFailureClass,
    code: &'static str,
    summary: &'static str,
    accepted: bool,
) -> FailureDiagnostic {
    static_failure_with_causes(
        phase,
        last_completed_phase,
        class,
        code,
        summary,
        Vec::new(),
        accepted,
    )
}

fn static_failure_with_causes(
    phase: DiagnosticPhase,
    last_completed_phase: Option<DiagnosticPhase>,
    class: DiagnosticFailureClass,
    code: &'static str,
    summary: &'static str,
    causes: Vec<String>,
    accepted: bool,
) -> FailureDiagnostic {
    FailureDiagnostic::build_static_code(
        FailureDiagnosticInput {
            failed_phase: phase,
            last_completed_phase,
            class,
            disposition: FailureDisposition::Fatal,
            code: String::new(),
            summary: summary.to_owned(),
            causes,
            stderr_observed: false,
            stderr_line_count: 0,
            stderr_scope: None,
            stderr_tail: None,
            stderr_redaction: None,
            retry_after_ms: None,
            reset_at_ms: None,
            prompt_may_have_been_accepted: accepted,
        },
        code,
        &DiagnosticRedactor::default(),
    )
    .expect("bridge-owned smoke diagnostic is valid")
}

fn safe_error_category(
    error: &BridgeError,
) -> (DiagnosticFailureClass, &'static str, &'static str) {
    use DiagnosticFailureClass as Class;
    match error {
        BridgeError::ModelNotAvailable => (Class::Model, "smoke.model", "Model unavailable"),
        BridgeError::AgentNotAuthenticated | BridgeError::AuthRequired { .. } => (
            Class::Authentication,
            "smoke.authentication",
            "Agent authentication failed",
        ),
        BridgeError::AgentTimedOut | BridgeError::CancelTimeout => {
            (Class::Timeout, "smoke.timeout", "Agent turn timed out")
        }
        BridgeError::AgentCrashed { .. } => (
            Class::AgentProcess,
            "smoke.agent_process",
            "Agent process failed",
        ),
        BridgeError::AgentOverloaded => (
            Class::Overloaded,
            "smoke.overloaded",
            "Agent reported overload",
        ),
        BridgeError::ConfigInvalid { .. }
        | BridgeError::ConfigMismatch { .. }
        | BridgeError::ConfigReseedRequired { .. }
        | BridgeError::InvalidRequest { .. } => {
            (Class::Config, "smoke.config", "Smoke configuration failed")
        }
        BridgeError::PermissionDenied | BridgeError::PermissionRequired { .. } => (
            Class::Protocol,
            "smoke.tool_refused",
            "Agent attempted a disallowed tool operation",
        ),
        BridgeError::FrameError => (
            Class::Protocol,
            "smoke.terminal_contract",
            "Agent response did not satisfy the smoke terminal contract",
        ),
        _ => (Class::Unknown, "smoke.failure", "Smoke attempt failed"),
    }
}

fn is_timeout_failure(error: &BridgeError) -> bool {
    if matches!(
        error,
        BridgeError::AgentTimedOut | BridgeError::CancelTimeout
    ) {
        return true;
    }
    if let BridgeError::AgentFailure { diagnostic } = error {
        return diagnostic.class() == DiagnosticFailureClass::Timeout;
    }
    false
}

fn strip_stderr_text(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("stderr_tail");
            map.remove("stderr_redaction");
            for value in map.values_mut() {
                strip_stderr_text(value);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(strip_stderr_text),
        _ => {}
    }
}

#[derive(Default)]
struct SmokeRichSink {
    tool_events: AtomicU64,
}

impl SmokeRichSink {
    fn tool_event_count(&self) -> u64 {
        self.tool_events.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl RichEventSink for SmokeRichSink {
    fn record(&self, kind: OrchEventKind) {
        if matches!(
            kind,
            OrchEventKind::ToolCall { .. } | OrchEventKind::ToolCallUpdate { .. }
        ) {
            self.tool_events.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn flush(&self) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct DenyAllPolicy;

impl PolicyEngine for DenyAllPolicy {
    fn decide(
        &self,
        _req: &PermissionRequest,
        _ctx: &SessionContext,
    ) -> Result<PermissionDecision, BridgeError> {
        Err(BridgeError::PermissionDenied)
    }
}

struct DrainResult {
    turn: TurnRecord,
    configure_calls: u8,
    error: Option<BridgeError>,
    static_failure: Option<FailureDiagnostic>,
    deadline_timeout: Option<DeadlineTimeoutContext>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeadlineTimeoutContext {
    failed_phase: DiagnosticPhase,
    last_completed_phase: Option<DiagnosticPhase>,
    prompt_may_have_been_accepted: bool,
}

enum DeadlineFirst<T> {
    Completed(T),
    TimedOut { future_polled: bool },
}

enum ResolveOnce {
    Resolved(Resolved),
    Failed(BridgeError),
    TimedOut,
}

fn turn_failure_phase(turn: &TurnRecord) -> DiagnosticPhase {
    if turn.prompt_calls == 0 {
        DiagnosticPhase::ConfigApply
    } else if turn.terminal_state == "prompt_failed" {
        DiagnosticPhase::PromptStart
    } else if matches!(
        turn.terminal_state,
        "eof_without_terminal" | "backend_error" | "timeout"
    ) {
        DiagnosticPhase::PromptStream
    } else {
        DiagnosticPhase::PromptFinish
    }
}

async fn resolve_once(
    registry: &dyn AgentRegistry,
    agent: &AgentId,
    observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
    deadline: tokio::time::Instant,
) -> ResolveOnce {
    match deadline_first(deadline, registry.resolve_observed(agent, observer)).await {
        DeadlineFirst::TimedOut { .. } => ResolveOnce::TimedOut,
        DeadlineFirst::Completed(Err(error)) => ResolveOnce::Failed(error),
        DeadlineFirst::Completed(Ok(resolved)) => ResolveOnce::Resolved(resolved),
    }
}

async fn deadline_first<F>(deadline: tokio::time::Instant, future: F) -> DeadlineFirst<F::Output>
where
    F: std::future::Future,
{
    // A newly constructed `Sleep` can require a timer-driver turn even when synchronous work has just
    // crossed its deadline. Refuse from the monotonic clock before constructing or polling either branch.
    if tokio::time::Instant::now() >= deadline {
        return DeadlineFirst::TimedOut {
            future_polled: false,
        };
    }
    // `tokio::time::timeout_at` polls its inner future before its delay. Use one biased deadline-first
    // primitive for every billable stage so an already-expired (or simultaneously-ready) deadline
    // cannot give resolver/configure/prompt/drain one last poll.
    let future_polled = std::sync::atomic::AtomicBool::new(false);
    let tracked = async {
        future_polled.store(true, Ordering::Relaxed);
        future.await
    };
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => DeadlineFirst::TimedOut {
            future_polled: future_polled.load(Ordering::Relaxed),
        },
        output = tracked => DeadlineFirst::Completed(output),
    }
}

// Used only for the prompt handoff, never registry storage, configuration, or cleanup.
// Accounting writes its dispatch barrier before this boundary observes the actual inner poll.
struct SmokePromptBoundary {
    inner: Arc<dyn AgentBackend>,
    polled: Arc<std::sync::atomic::AtomicBool>,
    deadline: tokio::time::Instant,
}

#[async_trait::async_trait]
impl AgentBackend for SmokePromptBoundary {
    async fn prompt(
        &self,
        _: &SessionId,
        _: Vec<Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        match deadline_first(self.deadline, async {
            self.polled.store(true, Ordering::Relaxed);
            self.inner
                .prompt_with_observers(session, parts, observers)
                .await
        })
        .await
        {
            DeadlineFirst::Completed(result) => result,
            DeadlineFirst::TimedOut { .. } => Err(BridgeError::AgentTimedOut),
        }
    }

    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.inner.cancel(session).await
    }

    fn session_catalog(&self, session: &SessionId) -> Option<bridge_core::catalog::AgentCaps> {
        self.inner.session_catalog(session)
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_one(
    backend: Arc<dyn AgentBackend>,
    session: &SessionId,
    spec: &SessionSpec,
    observer: Arc<InMemoryDiagnosticObserver>,
    rich: Arc<SmokeRichSink>,
    mut history: Option<&mut SmokeHistoryGuard>,
    accounting: &mut Option<PreparedUsageAttemptV1>,
    deadline: tokio::time::Instant,
    fallback_cwd: Option<&crate::local_file::PinnedDirectory>,
) -> DrainResult {
    let mut turn = TurnRecord::default();

    let cwd_drift = |configure_calls| DrainResult {
        turn: TurnRecord {
            terminal_state: "config_failed",
            ..TurnRecord::default()
        },
        configure_calls,
        error: None,
        static_failure: Some(static_failure(
            DiagnosticPhase::ConfigApply,
            DiagnosticFailureClass::Config,
            "smoke.fallback_cwd_drift",
            "Fallback smoke cwd identity changed before host execution",
            false,
        )),
        deadline_timeout: None,
    };
    if fallback_cwd.is_some_and(|cwd| !cwd.current_path_matches()) {
        return cwd_drift(0);
    }

    let configure_calls =
        match deadline_first(deadline, backend.configure_session(session, spec)).await {
            DeadlineFirst::TimedOut { future_polled } => {
                turn.terminal_state = "timeout";
                return DrainResult {
                    turn,
                    configure_calls: u8::from(future_polled),
                    error: Some(BridgeError::AgentTimedOut),
                    static_failure: None,
                    deadline_timeout: Some(DeadlineTimeoutContext {
                        failed_phase: DiagnosticPhase::ConfigApply,
                        last_completed_phase: Some(DiagnosticPhase::Resolve),
                        prompt_may_have_been_accepted: false,
                    }),
                };
            }
            DeadlineFirst::Completed(Err(error)) => {
                turn.terminal_state = "config_failed";
                return DrainResult {
                    turn,
                    configure_calls: 1,
                    error: Some(error),
                    static_failure: None,
                    deadline_timeout: None,
                };
            }
            DeadlineFirst::Completed(Ok(())) => 1,
        };

    // ACP configure only stashes SessionSpec; lazy session mint happens at prompt. Revalidate after
    // configure so a replacement in that exact window cannot reach the billable handoff. A later
    // replacement is still pinned by the host process spawn context and object-addressed ACP cwd.
    if fallback_cwd.is_some_and(|cwd| !cwd.current_path_matches()) {
        return cwd_drift(configure_calls);
    }

    let rich_dyn: Arc<dyn RichEventSink> = rich.clone();
    let diagnostic_dyn: Arc<dyn bridge_core::ports::DiagnosticObserver> = observer;
    let provider_prompt_polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let prompt_backend = Arc::new(SmokePromptBoundary {
        inner: backend,
        polled: provider_prompt_polled.clone(),
        deadline,
    });
    let prompt = async {
        if let Some(history) = history.as_deref_mut() {
            history.mark_prompt_dispatch().await?;
        }
        let parts = vec![Part {
            text: FIXED_PROMPT.to_owned(),
        }];
        let observers = BackendObservers::new(diagnostic_dyn, Some(rich_dyn));
        if let Some(attempt) = accounting.take() {
            bridge_core::accounting_backend::AccountingBackendV1::new(prompt_backend)
                .prompt_accounted_v1(session, parts, attempt, Some(observers))
                .await
        } else {
            prompt_backend
                .prompt_with_observers(session, parts, observers)
                .await
        }
    };
    let stream = match deadline_first(deadline, prompt).await {
        DeadlineFirst::TimedOut { .. } => {
            let provider_polled = provider_prompt_polled.load(Ordering::Relaxed);
            turn.prompt_calls = u8::from(provider_polled);
            turn.terminal_state = "timeout";
            return DrainResult {
                turn,
                configure_calls,
                error: Some(BridgeError::AgentTimedOut),
                static_failure: None,
                deadline_timeout: Some(DeadlineTimeoutContext {
                    failed_phase: DiagnosticPhase::PromptStart,
                    last_completed_phase: Some(DiagnosticPhase::ConfigApply),
                    prompt_may_have_been_accepted: provider_polled,
                }),
            };
        }
        DeadlineFirst::Completed(Err(BridgeError::AgentTimedOut))
            if !provider_prompt_polled.load(Ordering::Relaxed)
                && tokio::time::Instant::now() >= deadline =>
        {
            turn.terminal_state = "timeout";
            return DrainResult {
                turn,
                configure_calls,
                error: Some(BridgeError::AgentTimedOut),
                static_failure: None,
                deadline_timeout: Some(DeadlineTimeoutContext {
                    failed_phase: DiagnosticPhase::PromptStart,
                    last_completed_phase: Some(DiagnosticPhase::ConfigApply),
                    prompt_may_have_been_accepted: false,
                }),
            };
        }
        DeadlineFirst::Completed(Err(error)) => {
            let provider_polled = provider_prompt_polled.load(Ordering::Relaxed);
            turn.prompt_calls = u8::from(provider_polled);
            turn.terminal_state = if provider_polled {
                "prompt_failed"
            } else {
                "durable_evidence_failed"
            };
            return DrainResult {
                turn,
                configure_calls,
                error: Some(error),
                static_failure: (!provider_polled).then(|| {
                    static_failure(
                        DiagnosticPhase::PromptStart,
                        DiagnosticFailureClass::Persistence,
                        "smoke.durable_evidence_unavailable",
                        "Smoke prompt-dispatch evidence could not be persisted",
                        false,
                    )
                }),
                deadline_timeout: None,
            };
        }
        DeadlineFirst::Completed(Ok(stream)) => {
            turn.prompt_calls = 1;
            stream
        }
    };

    match deadline_first(deadline, drain_stream(stream, Arc::clone(&rich))).await {
        DeadlineFirst::TimedOut { .. } => {
            turn.terminal_state = "timeout";
            turn.tool_event_count = rich.tool_event_count();
            DrainResult {
                turn,
                configure_calls,
                error: Some(BridgeError::AgentTimedOut),
                static_failure: None,
                deadline_timeout: Some(DeadlineTimeoutContext {
                    failed_phase: DiagnosticPhase::PromptStream,
                    last_completed_phase: Some(DiagnosticPhase::PromptStart),
                    prompt_may_have_been_accepted: true,
                }),
            }
        }
        DeadlineFirst::Completed(mut result) => {
            result.configure_calls = configure_calls;
            result
        }
    }
}

fn apply_execute_result(state: &mut ArtifactState, result: DrainResult) -> bool {
    let DrainResult {
        turn,
        configure_calls,
        error,
        static_failure,
        deadline_timeout,
    } = result;
    state.artifact.session.configure_calls = configure_calls;
    state.artifact.turn = turn;
    let failed = error.is_some() || static_failure.is_some();

    if let Some(failure) = static_failure {
        state.artifact.attempt.prompt_may_have_been_accepted |=
            failure.prompt_may_have_been_accepted();
        state.failure = Some(failure);
    } else if let Some(error) = &error {
        state.artifact.attempt.timed_out = is_timeout_failure(error);
        if let Some(context) = deadline_timeout {
            debug_assert!(matches!(error, BridgeError::AgentTimedOut));
            state.fail_deadline_timeout(context);
        } else {
            let accepted = state.artifact.turn.prompt_calls == 1;
            let phase = turn_failure_phase(&state.artifact.turn);
            state.fail_turn_error(error, phase, accepted);
        }
    } else {
        debug_assert!(deadline_timeout.is_none());
        state.artifact.success = true;
        state.artifact.attempt.prompt_may_have_been_accepted = true;
    }

    failed
}

async fn drain_stream(
    mut stream: bridge_core::ports::BackendStream,
    rich: Arc<SmokeRichSink>,
) -> DrainResult {
    let mut turn = TurnRecord {
        prompt_calls: 1,
        ..TurnRecord::default()
    };
    let mut captured = Vec::new();
    let mut capture_overflow = false;
    let mut preview_buf = Vec::new();
    let mut preview_truncated = false;
    let mut text_chunks: u64 = 0;
    let mut final_answer_chunks: u64 = 0;
    let mut pong_seen = false;
    let mut pong_tail = Vec::with_capacity(3);
    let mut usage: Option<UsageSnapshot> = None;
    let mut invalid_cost_observed = false;

    while let Some(update) = stream.next().await {
        match update {
            Err(error) => {
                turn.terminal_state = "backend_error";
                turn.tool_event_count = rich.tool_event_count();
                turn.usage =
                    usage.map(|value| smoke_usage_with_history(value, invalid_cost_observed));
                if turn.text_bytes > 0 {
                    populate_mismatch_diagnostics(
                        &mut turn,
                        text_chunks,
                        final_answer_chunks,
                        pong_seen,
                        &preview_buf,
                        preview_truncated,
                    );
                }
                return DrainResult {
                    turn,
                    configure_calls: 0,
                    error: Some(error),
                    static_failure: None,
                    deadline_timeout: None,
                };
            }
            Ok(update @ (Update::Text(_) | Update::FinalAnswer(_))) => {
                let is_final = matches!(update, Update::FinalAnswer(_));
                let (Update::Text(text) | Update::FinalAnswer(text)) = update else {
                    unreachable!();
                };
                if is_final {
                    final_answer_chunks = final_answer_chunks.saturating_add(1);
                } else {
                    text_chunks = text_chunks.saturating_add(1);
                }
                if !pong_seen {
                    let bytes = text.as_bytes();
                    if bytes.windows(4).any(|w| w == b"PONG") {
                        pong_seen = true;
                    } else if !pong_tail.is_empty() && !bytes.is_empty() {
                        let boundary_take = bytes.len().min(3);
                        let mut window = Vec::with_capacity(pong_tail.len() + boundary_take);
                        window.extend_from_slice(&pong_tail);
                        window.extend_from_slice(&bytes[..boundary_take]);
                        if window.windows(4).any(|w| w == b"PONG") {
                            pong_seen = true;
                        }
                    }
                    if !pong_seen && !bytes.is_empty() {
                        pong_tail.extend_from_slice(bytes);
                        if pong_tail.len() > 3 {
                            let drop_n = pong_tail.len() - 3;
                            pong_tail.drain(..drop_n);
                        }
                    }
                }
                turn.text_bytes = turn.text_bytes.saturating_add(text.len() as u64);
                if preview_buf.len() < MAX_RAW_PREVIEW_CAPTURE_BYTES {
                    let remaining = MAX_RAW_PREVIEW_CAPTURE_BYTES - preview_buf.len();
                    if text.len() > remaining {
                        preview_buf.extend_from_slice(&text.as_bytes()[..remaining]);
                        preview_truncated = true;
                    } else {
                        preview_buf.extend_from_slice(text.as_bytes());
                    }
                } else if !text.is_empty() {
                    preview_truncated = true;
                }
                if captured.len().saturating_add(text.len()) <= MAX_CAPTURED_TEXT_BYTES {
                    captured.extend_from_slice(text.as_bytes());
                } else {
                    capture_overflow = true;
                    captured.clear();
                }
            }
            Ok(Update::Permission(_)) => {
                turn.permission_update_count = turn.permission_update_count.saturating_add(1);
            }
            Ok(Update::Usage(next)) => {
                invalid_cost_observed |= next
                    .cost
                    .as_ref()
                    .is_some_and(|cost| !cost.amount.is_finite() || cost.amount < 0.0);
                let mut next = next;
                if let Some(previous) = &usage {
                    next.merge_missing_from(previous);
                }
                usage = Some(next);
            }
            Ok(Update::Done { stop_reason, .. }) => {
                let safe_reason = safe_stop_reason(&stop_reason);
                turn.stop_reason = Some(safe_reason);
                turn.terminal_state = if safe_reason == "cancelled" {
                    "cancelled"
                } else if matches!(safe_reason, "end_turn" | "stop") {
                    "completed"
                } else {
                    "non_success_terminal"
                };
                break;
            }
        }
    }

    let _ = rich.flush().await;
    turn.tool_event_count = rich.tool_event_count();
    turn.usage = usage.map(|value| smoke_usage_with_history(value, invalid_cost_observed));
    if turn.stop_reason.is_none() {
        turn.terminal_state = "eof_without_terminal";
    }
    turn.exact_pong = !capture_overflow && captured.as_slice() == b"PONG";
    if !turn.exact_pong && (turn.text_bytes > 0 || turn.terminal_state == "completed") {
        populate_mismatch_diagnostics(
            &mut turn,
            text_chunks,
            final_answer_chunks,
            pong_seen,
            &preview_buf,
            preview_truncated,
        );
    }

    let successful = turn.terminal_state == "completed"
        && turn.exact_pong
        && turn.tool_event_count == 0
        && turn.permission_update_count == 0;
    let error = (!successful).then_some(BridgeError::FrameError);
    DrainResult {
        turn,
        configure_calls: 0,
        error,
        static_failure: None,
        deadline_timeout: None,
    }
}

fn populate_mismatch_diagnostics(
    turn: &mut TurnRecord,
    text_chunks: u64,
    final_answer_chunks: u64,
    pong_seen: bool,
    preview_buf: &[u8],
    preview_truncated: bool,
) {
    turn.text_chunk_count = Some(text_chunks);
    turn.final_answer_chunk_count = Some(final_answer_chunks);
    turn.contains_pong = Some(pong_seen);
    if !preview_buf.is_empty() {
        turn.raw_output_preview = Some(String::from_utf8_lossy(preview_buf).into_owned());
        turn.raw_output_preview_truncated = preview_truncated;
    }
}

fn attach_redacted_output_preview(
    turn: &mut TurnRecord,
    include_preview: bool,
    redactor: &DiagnosticRedactor,
) {
    let raw = turn.raw_output_preview.take();
    let truncated = std::mem::take(&mut turn.raw_output_preview_truncated);
    // Fail closed when the raw capture was clipped: `sanitize_text` strips control characters and
    // collapses URL/home/secret spans before applying the 512-byte preview cap, so a credential
    // straddling the 4 KiB capture cutoff could otherwise shift left into the preview unmatched.
    if !include_preview || turn.exact_pong || truncated {
        return;
    }
    if let Some(raw) = raw {
        let redacted = redactor.sanitize_stderr_line(&raw, MAX_OUTPUT_PREVIEW_BYTES);
        if !redacted.is_empty() {
            turn.redacted_output_preview = Some(redacted);
            turn.output_preview_redaction = Some("best_effort");
        }
    }
}

fn safe_stop_reason(reason: &str) -> &'static str {
    match reason {
        "end_turn" => "end_turn",
        "stop" => "stop",
        "cancelled" => "cancelled",
        "max_tokens" => "max_tokens",
        "max_turn_requests" => "max_turn_requests",
        "max_tool_rounds" => "max_tool_rounds",
        "refusal" => "refusal",
        _ => "other",
    }
}

fn smoke_usage_with_history(value: UsageSnapshot, invalid_cost_observed: bool) -> SmokeUsage {
    let invalid_cost_observed = invalid_cost_observed
        || value
            .cost
            .as_ref()
            .is_some_and(|cost| !cost.amount.is_finite() || cost.amount < 0.0);
    if invalid_cost_observed {
        return SmokeUsage {
            used: value.used,
            size: value.size,
            cost: None,
            cost_rejected: Some("negative_or_non_finite"),
            terminal: value.terminal,
            at_ms: value.at_ms,
        };
    }
    let (cost, cost_rejected) = match value.cost {
        Some(cost) if cost.amount.is_finite() && cost.amount >= 0.0 => (
            Some(SmokeCost {
                amount: cost.amount,
                currency: if cost.currency.len() == 3
                    && cost.currency.bytes().all(|byte| byte.is_ascii_uppercase())
                {
                    cost.currency
                } else {
                    "unknown".into()
                },
            }),
            None,
        ),
        Some(_) => (None, Some("negative_or_non_finite")),
        None => (None, None),
    };
    SmokeUsage {
        used: value.used,
        size: value.size,
        cost,
        cost_rejected,
        terminal: value.terminal,
        at_ms: value.at_ms,
    }
}

pub(crate) fn execution_mode(entry: &bridge_core::domain::AgentEntry) -> &'static str {
    match entry.kind {
        AgentKind::Api => "remote_api",
        AgentKind::ContainerRw => "container_rw",
        AgentKind::Acp if entry.sandbox.is_some() => "container_ro",
        AgentKind::Acp => "host",
    }
}

pub(crate) fn artifact_redactor(
    entry: &bridge_core::domain::AgentEntry,
    session_cwd: Option<&SessionCwd>,
) -> DiagnosticRedactor {
    let mut known_values: Vec<String> = entry
        .api_key_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .into_iter()
        .collect();
    let cwd = session_cwd
        .map(SessionCwd::as_str)
        .or(entry.session_cwd.as_deref())
        .or(entry.cwd.as_deref())
        .unwrap_or_default();
    known_values.extend(bridge_core::mcp::env_redaction_values(&entry.mcp, cwd));
    DiagnosticRedactor::new(known_values)
}

fn authentication(
    entry: &bridge_core::domain::AgentEntry,
    redactor: &DiagnosticRedactor,
) -> AuthenticationRecord {
    if entry.kind == AgentKind::Api {
        if let Some(name) = &entry.api_key_env {
            return AuthenticationRecord::ApiKeyEnv {
                name: redactor.sanitize_diagnostic_id(name.clone()),
                present: std::env::var_os(name).is_some(),
            };
        }
        return AuthenticationRecord::NotApplicable;
    }
    if entry.pre_authenticated {
        AuthenticationRecord::PreAuthenticated
    } else if let Some(method) = &entry.auth_method {
        AuthenticationRecord::ConfiguredMethod {
            method: redactor.sanitize_diagnostic_id(method.clone()),
        }
    } else {
        AuthenticationRecord::Automatic
    }
}

pub(crate) fn authentication_wire_value(
    entry: &bridge_core::domain::AgentEntry,
    session_cwd: Option<&SessionCwd>,
) -> Value {
    serde_json::to_value(authentication(
        entry,
        &artifact_redactor(entry, session_cwd),
    ))
    .expect("authentication record is always JSON-serializable")
}

fn artifact_provenance(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    agent: &AgentId,
    redactor: &DiagnosticRedactor,
) -> Vec<doctor::CheckResult> {
    let mut rows = doctor::provenance_rows_for_agent(snapshot, agent);
    let auth_check = format!("provenance:{}:auth", agent.as_str());
    sanitize_provenance_rows(&mut rows, &auth_check, redactor);
    rows
}

fn sanitize_provenance_rows(
    rows: &mut [doctor::CheckResult],
    auth_check: &str,
    redactor: &DiagnosticRedactor,
) {
    for row in rows {
        if row.check == auth_check {
            // The doctor row contains arbitrary configured ids as human-readable text. The smoke
            // artifact carries the same path separately through tagged all-or-nothing ids.
            row.detail = "authentication path recorded in target.authentication".into();
        }
        row.detail = redactor.sanitize_stderr_line(&row.detail, MAX_ARTIFACT_TEXT_BYTES);
        row.remedy = redactor.sanitize_stderr_line(&row.remedy, MAX_ARTIFACT_TEXT_BYTES);
    }
}

fn sanitize_optional_artifact_text(value: &mut Option<String>, redactor: &DiagnosticRedactor) {
    if let Some(value) = value {
        *value = redactor.sanitize_stderr_line(value, MAX_ARTIFACT_TEXT_BYTES);
    }
}

fn effective_record(
    config: &EffectiveConfig,
    redactor: &DiagnosticRedactor,
) -> EffectiveConfigRecord {
    EffectiveConfigRecord {
        model: config
            .model
            .as_deref()
            .map(|value| redactor.sanitize_stderr_line(value, MAX_ARTIFACT_TEXT_BYTES)),
        effort: config.effort.as_ref().map(crate::effort_to_string),
        mode: config
            .mode
            .as_deref()
            .map(|value| redactor.sanitize_stderr_line(value, MAX_ARTIFACT_TEXT_BYTES)),
    }
}

fn canonical_session_cwd(path: &Path) -> Result<SessionCwd, ()> {
    let canonical = std::fs::canonicalize(path).map_err(|_| ())?;
    if !canonical.is_dir() {
        return Err(());
    }
    SessionCwd::parse(&canonical.to_string_lossy()).map_err(|_| ())
}

async fn cleanup_backend(
    backend: Arc<dyn AgentBackend>,
    session: &SessionId,
    observer: Arc<InMemoryDiagnosticObserver>,
    cancel_first: bool,
    run_scoped_backstop_active: bool,
) -> CleanupOutcome {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(CLEANUP_TIMEOUT_SECS);
    cleanup_backend_until(
        backend,
        session,
        observer,
        cancel_first,
        run_scoped_backstop_active,
        deadline,
    )
    .await
}

async fn cleanup_backend_until(
    backend: Arc<dyn AgentBackend>,
    session: &SessionId,
    observer: Arc<InMemoryDiagnosticObserver>,
    cancel_first: bool,
    run_scoped_backstop_active: bool,
    deadline: tokio::time::Instant,
) -> CleanupOutcome {
    let (cancel, cancel_error) = if cancel_first {
        cleanup_step(tokio::time::timeout_at(deadline, backend.cancel(session)).await)
    } else {
        ("not_needed", None)
    };
    let observer: Arc<dyn bridge_core::ports::DiagnosticObserver> = observer;
    let (release, release_error) = release_cleanup_step(
        tokio::time::timeout_at(
            deadline,
            backend.release_session_observed(session, observer),
        )
        .await,
    );
    let (retire, retire_error) =
        cleanup_step(tokio::time::timeout_at(deadline, backend.retire()).await);
    CleanupOutcome {
        record: CleanupRecord {
            grace_timeout_secs: CLEANUP_TIMEOUT_SECS,
            cancel,
            release,
            retire,
            run_scoped_backstop: if run_scoped_backstop_active {
                "invoked_best_effort"
            } else {
                "not_needed"
            },
        },
        error: cancel_error.or(release_error).or(retire_error),
    }
}

fn cleanup_step<T>(
    result: Result<Result<T, BridgeError>, tokio::time::error::Elapsed>,
) -> (&'static str, Option<BridgeError>) {
    match result {
        Ok(Ok(_)) => ("completed", None),
        Ok(Err(error)) => ("failed", Some(error)),
        Err(_) => ("timed_out", Some(BridgeError::AgentTimedOut)),
    }
}

fn release_cleanup_step(
    result: Result<Result<BackendCleanupDispositionV1, BridgeError>, tokio::time::error::Elapsed>,
) -> (&'static str, Option<BridgeError>) {
    match result {
        Ok(Ok(BackendCleanupDispositionV1::Complete)) => ("completed", None),
        Ok(Ok(BackendCleanupDispositionV1::Unknown)) => ("unknown", None),
        Ok(Ok(BackendCleanupDispositionV1::Retained)) => ("retained", None),
        Ok(Ok(BackendCleanupDispositionV1::Preserved)) => ("preserved", None),
        Ok(Err(error)) => ("failed", Some(error)),
        Err(_) => ("timed_out", Some(BridgeError::AgentTimedOut)),
    }
}

fn apply_cleanup_outcome(state: &mut ArtifactState, primary_failed: bool, cleanup: CleanupOutcome) {
    state.artifact.cleanup = cleanup.record;
    if primary_failed {
        if cleanup.error.is_some() {
            state.failure = state
                .failure
                .take()
                .map(FailureDiagnostic::with_secondary_teardown_marker);
        }
    } else if let Some(error) = cleanup.error {
        state.artifact.success = false;
        if matches!(
            error,
            BridgeError::AgentTimedOut | BridgeError::CancelTimeout
        ) {
            state.fail_static(
                DiagnosticPhase::Teardown,
                DiagnosticFailureClass::Timeout,
                "smoke.cleanup_timeout",
                "Smoke cleanup grace timed out",
                true,
            );
        } else {
            state.fail_error(&error, DiagnosticPhase::Teardown, true);
        }
    }
}

async fn prepare_smoke_accounting(
    accounting: Option<&AccountingV1>,
    owner: bridge_core::ids::AttemptIdentity,
    agent: &AgentId,
    effective: &EffectiveConfig,
) -> Result<bridge_core::translator::PreparedAccountingTurnV1, BridgeError> {
    let accounting = accounting.ok_or(BridgeError::StoreFailure)?;
    bridge_core::translator::AccountingSelectionV1::new(
        owner,
        UsageAttributionV1 {
            agent: agent.as_str().into(),
            effective_model: effective.model.clone(),
            effective_effort: effective.effort.as_ref().map(crate::effort_to_string),
            effective_mode: effective.mode.clone(),
            attempt_kind: "smoke".into(),
            ..Default::default()
        },
    )?
    .start(accounting)
    .await
}

async fn run_attempt(args: &SmokeArgs) -> SmokeArtifactV2 {
    let mut state = ArtifactState::new(args);
    eprintln!(
        "execution_id={}",
        state.artifact.attempt.execution_id.as_str()
    );
    eprintln!("attempt_id={}", state.artifact.attempt.attempt_id.as_str());

    let config_file = match crate::local_file::read_regular_file_bounded(
        &args.config,
        "smoke config",
        MAX_CONFIG_BYTES,
    ) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.config_path",
                "Smoke config must be one bounded regular file",
                false,
            );
            return state.finalize(args.include_redacted_stderr).await;
        }
    };
    let config_path = config_file.canonical_path.clone();
    state.artifact.request.canonical_config_path = Some(config_path.to_string_lossy().into_owned());
    state.artifact.request.config_sha256 = Some(config_file.sha256.clone());

    if let Some(guard) = &args.fallback_guard {
        if guard.expected_config_sha256 != config_file.sha256 {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.fallback_config_drift",
                "Fallback smoke config changed after planning",
                false,
            );
            return state.finalize(args.include_redacted_stderr).await;
        }
        let executable = std::env::current_exe().ok().and_then(|path| {
            crate::local_file::read_regular_file_bounded(
                &path,
                "smoke executable",
                MAX_EXECUTABLE_BYTES,
            )
            .ok()
        });
        if executable.as_ref().map(|file| file.sha256.as_str())
            != Some(guard.expected_executable_sha256.as_str())
        {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.fallback_executable_drift",
                "Fallback smoke executable changed after planning",
                false,
            );
            return state.finalize(args.include_redacted_stderr).await;
        }
    }

    let raw = match std::str::from_utf8(&config_file.bytes) {
        Ok(raw) => raw,
        Err(_) => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.config_utf8",
                "Smoke config is not valid UTF-8",
                false,
            );
            return state.finalize(args.include_redacted_stderr).await;
        }
    };
    let (cfg, billing) = match crate::config::RegistryConfig::parse(raw).and_then(|cfg| {
        let billing = cfg.billing_provider_v1()?;
        Ok((cfg, billing))
    }) {
        Ok(configured) => configured,
        Err(_) => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.config_load",
                "Smoke config could not be loaded",
                false,
            );
            return state.finalize(args.include_redacted_stderr).await;
        }
    };
    let selected_store = match cfg.store.as_ref() {
        Some(store) => {
            let base = config_path.parent().unwrap_or_else(|| Path::new("."));
            let path = Path::new(&store.path);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                base.join(path)
            };
            let opened = bridge_store::sqlite::SqliteStore::open_shared_history(&path)
                .map(Arc::new)
                .map_err(|error| error.reason);
            #[cfg(test)]
            crate::history_route_witness("Smoke", "ConfiguredShared");
            opened
        }
        None => {
            let opened = bridge_store::sqlite::select_platform_history()
                .and_then(|selection| selection.open_concurrent())
                .map(Arc::new)
                .map_err(|error| error.reason);
            #[cfg(test)]
            crate::history_route_witness("Smoke", "SelectedConcurrent");
            opened
        }
    };
    let accounting = selected_store.as_ref().ok().map(|store| {
        let accounting = AccountingV1 {
            billing: Some(billing.clone()),
            ..AccountingV1::new(store.clone())
        };
        #[cfg(test)]
        if let Ok(clock) = TEST_ACCOUNTING_CLOCK.try_with(Arc::clone) {
            return AccountingV1 {
                clock,
                ..accounting
            };
        }
        accounting
    });
    let history_selection: bridge_coordinator::WorkflowHistorySelection =
        selected_store.map(|store| store as Arc<dyn WorkflowHistoryStore>);
    let identity = bridge_core::ids::AttemptIdentity {
        execution_id: state.artifact.attempt.execution_id.clone(),
        attempt_id: state.artifact.attempt.attempt_id.clone(),
        ordinal: 0,
        parent_attempt_id: None,
    };
    let mut history_guard = match bridge_coordinator::admit_direct_attempt_with_history(
        history_selection,
        smoke_workflow_observer(),
        identity.clone(),
        bridge_core::workflow_history::ExecutionSurface::Smoke,
        "smoke",
        "direct",
        "fixed_pong".into(),
        false,
        bridge_core::task_store::system_wall_now_ms(),
        "smoke_aborted",
    )
    .await
    {
        Ok(history) => history,
        Err(_) => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Persistence,
                "smoke.durable_evidence_unavailable",
                "Smoke durable evidence admission was refused",
                false,
            );
            tracing::warn!(
                reason = "durable_evidence_unavailable",
                "smoke durable evidence admission refused"
            );
            return state.finalize(args.include_redacted_stderr).await;
        }
    };

    // Start the one absolute deadline before accounting/configuration preparation and provenance. These
    // pre-spawn phases therefore consume the same bounded budget as resolve/configure/prompt/drain;
    // an eventually-returning recovery can never age an accepted OAuth credential past the
    // preflight runway and then receive a fresh turn deadline.
    state.artifact.attempt.started_at_ms = diagnostic_timestamp_ms();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.timeout_secs);
    // Freeze available selection metadata before validation can refuse the admitted attempt.
    // This does not authorize resolution or provider execution.
    let selected = cfg
        .agents
        .iter()
        .find(|entry| entry.id == args.agent.as_str());
    let selected_config = EffectiveConfig {
        model: args
            .model
            .clone()
            .or_else(|| selected.and_then(|entry| entry.model.clone())),
        effort: args
            .effort
            .or_else(|| selected.and_then(|entry| entry.effort.as_deref()?.parse().ok())),
        mode: args
            .mode
            .clone()
            .or_else(|| selected.and_then(|entry| entry.mode.clone())),
    };
    // This preparation shares smoke's absolute deadline and freezes a distinct concrete turn
    // under the artifact's operation owner. No provider work may proceed without durable admission.
    let prepare =
        prepare_smoke_accounting(accounting.as_ref(), identity, &args.agent, &selected_config);
    match deadline_first(deadline, prepare).await {
        DeadlineFirst::Completed(Ok(prepared)) => state.accounting = Some(prepared.into_attempt()),
        result => {
            let timed_out = matches!(result, DeadlineFirst::TimedOut { .. });
            state.artifact.attempt.timed_out = timed_out;
            state.fail_static(
                DiagnosticPhase::Resolve,
                if timed_out {
                    DiagnosticFailureClass::Timeout
                } else {
                    DiagnosticFailureClass::Persistence
                },
                "smoke.durable_evidence_unavailable",
                "Smoke accounting preparation did not complete",
                false,
            );
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
    }

    let snapshot = match crate::validate_registry_config_contents(raw) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.config_load",
                "Smoke config could not be loaded",
                false,
            );
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
    };

    let entry = match snapshot.entries.iter().find(|entry| entry.id == args.agent) {
        Some(entry) => entry.clone(),
        None => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Config,
                "smoke.unknown_agent",
                "Selected smoke agent is not configured",
                false,
            );
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
    };
    // Once the selected entry is known, every later return must sanitize request fields with that
    // entry's credential set. A later, cwd-aware pass expands the set before target serialization.
    let early_session_cwd = args
        .session_cwd
        .as_deref()
        .and_then(|path| canonical_session_cwd(path).ok());
    let entry_redactor = artifact_redactor(&entry, early_session_cwd.as_ref());
    sanitize_optional_artifact_text(&mut state.artifact.request.model, &entry_redactor);
    sanitize_optional_artifact_text(&mut state.artifact.request.mode, &entry_redactor);
    if args.fallback_guard.is_some()
        && (!entry.host_fallback_eligible
            || !matches!(entry.kind, AgentKind::Acp)
            || entry.sandbox.is_some())
    {
        state.fail_static(
            DiagnosticPhase::Resolve,
            DiagnosticFailureClass::Config,
            "smoke.fallback_target_drift",
            "Fallback smoke target is no longer an eligible host ACP entry",
            false,
        );
        return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
            .await;
    }
    let session_cwd = match args.session_cwd.as_deref() {
        Some(path) => match canonical_session_cwd(path) {
            Ok(cwd) => {
                state.artifact.request.session_cwd = Some(cwd.as_str().to_owned());
                Some(cwd)
            }
            Err(()) => {
                state.fail_static(
                    DiagnosticPhase::ConfigApply,
                    DiagnosticFailureClass::Config,
                    "smoke.session_cwd",
                    "Smoke session cwd is not an existing directory",
                    false,
                );
                return finalize_smoke_with_history(
                    history_guard,
                    state,
                    args.include_redacted_stderr,
                )
                .await;
            }
        },
        None => None,
    };
    let mut pinned_session_cwd = None;
    if let Some(guard) = &args.fallback_guard {
        if session_cwd.as_ref() != Some(&guard.expected_session_cwd) {
            state.fail_static(
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Config,
                "smoke.fallback_cwd_drift",
                "Fallback smoke cwd identity changed after planning",
                false,
            );
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
        let pin = match crate::local_file::PinnedDirectory::open(
            Path::new(guard.expected_session_cwd.as_str()),
            &guard.expected_session_cwd,
            &guard.expected_session_cwd_identity,
            "fallback smoke cwd",
        ) {
            Ok(pin) => pin,
            Err(_) => {
                state.fail_static(
                    DiagnosticPhase::ConfigApply,
                    DiagnosticFailureClass::Config,
                    "smoke.fallback_cwd_drift",
                    "Fallback smoke cwd identity changed after planning",
                    false,
                );
                return finalize_smoke_with_history(
                    history_guard,
                    state,
                    args.include_redacted_stderr,
                )
                .await;
            }
        };
        pinned_session_cwd = Some(pin);
        // The source mount is authorization evidence only. After exact identity and containment pass,
        // host execution uses the separately pinned trusted cwd and never reads this mount path again,
        // so the source descriptor need not survive through target spawn.
        let source_mount = snapshot
            .entries
            .iter()
            .find(|entry| entry.id == guard.source_agent)
            .filter(|entry| execution_mode(entry) == "container_ro")
            .and_then(|entry| entry.sandbox.as_ref())
            .and_then(|sandbox| {
                crate::local_file::snapshot_directory(
                    Path::new(&sandbox.mount),
                    "fallback smoke source mount",
                )
                .ok()
            });
        if !source_mount.as_ref().is_some_and(|mount| {
            mount.canonical_cwd == guard.expected_source_mount
                && mount.identity == guard.expected_source_mount_identity
                && session_cwd
                    .as_ref()
                    .is_some_and(|cwd| cwd.is_under(&mount.canonical_cwd))
        }) {
            state.fail_static(
                DiagnosticPhase::ConfigApply,
                DiagnosticFailureClass::Config,
                "smoke.fallback_source_drift",
                "Fallback smoke source mount identity or containment changed after planning",
                false,
            );
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
    }

    let artifact_redactor = artifact_redactor(&entry, session_cwd.as_ref());
    sanitize_optional_artifact_text(&mut state.artifact.request.model, &artifact_redactor);
    sanitize_optional_artifact_text(&mut state.artifact.request.mode, &artifact_redactor);
    let overrides = AgentOverride {
        model: args.model.clone(),
        effort: args.effort,
        mode: args.mode.clone(),
    };
    let effective = effective_config(&entry, Some(&overrides));
    let provenance = artifact_provenance(&snapshot, &args.agent, &artifact_redactor);
    let stale_oauth = doctor::provenance_blocks_smoke_spawn(&provenance);
    state.artifact.target = Some(TargetRecord {
        execution_mode: execution_mode(&entry),
        provenance,
        authentication: authentication(&entry, &artifact_redactor),
        model_catalog: None,
    });
    if stale_oauth {
        state.fail_static(
            DiagnosticPhase::Authenticate,
            DiagnosticFailureClass::Authentication,
            "smoke.auth_credential_stale",
            "Claude OAuth credential is stale or lacks safe preflight runway",
            false,
        );
        return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
            .await;
    }

    // Guarded host fallback uses the ACP child's pinned process cwd and an object-addressed absolute
    // session cwd installed by make_spawn_fn. Ordinary smoke retains the explicit SessionSpec cwd.
    let execution_session_cwd = pinned_session_cwd
        .is_none()
        .then(|| session_cwd.clone())
        .flatten();
    let spec = SessionSpec {
        config: effective.clone(),
        cwd: execution_session_cwd,
    };
    state.artifact.session.effective_request =
        Some(effective_record(&effective, &artifact_redactor));

    let host = bridge_core::liveness::host_id();
    let instance_id = format!("{}-{}", std::process::id(), crate::implement::nonce(8));
    let lease = match bridge_core::liveness::acquire_lease(&instance_id) {
        Ok(lease) => lease,
        Err(_) => {
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Persistence,
                "smoke.lease",
                "Smoke run lease could not be acquired",
                false,
            );
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
    };
    let run = bridge_core::run_identity::RunHandle {
        instance_id: instance_id.clone(),
        host: host.clone(),
        lease: lease.path().to_string_lossy().into_owned(),
        start: epoch_secs(),
    };
    // A guarded fallback target is already proven to be unsandboxed ACP. Do not consult the degraded
    // container runtime while attempting to verify the independent host lane; this run cannot create a
    // container, so it needs neither orphan recovery nor a container run-end sweep.
    let run_guard = if args.fallback_guard.is_none() {
        // Smoke never runs [verify] — nothing to include here.
        recover_orphans(&snapshot, &config_path, &host, None);
        Some(RunEndGuard {
            runtimes: run_guard_runtimes(&snapshot, &config_path, None),
            instance_id,
        })
    } else {
        None
    };
    let policy: Arc<dyn PolicyEngine> = Arc::new(DenyAllPolicy);
    let host_process_cwd = pinned_session_cwd
        .as_ref()
        .map(|pin| crate::HostProcessCwd {
            pinned_directory: pin.file_handle(),
            acp_session_cwd: pin.acp_session_cwd(),
            retain_descriptor_after_exec: pin.retain_descriptor_after_exec(),
        });
    let spawn = make_spawn_fn(policy, config_path, run, None, 1, None, host_process_cwd);
    let registry = match Registry::new_bound_observed(snapshot, spawn) {
        Ok(registry) => Arc::new(registry),
        Err(error) => {
            state.fail_error(&error, DiagnosticPhase::Resolve, false);
            if run_guard.is_some() {
                state.artifact.cleanup = CleanupRecord::ordinary_pre_spawn_failure();
            }
            drop(run_guard);
            drop(lease);
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
    };

    if pinned_session_cwd
        .as_ref()
        .is_some_and(|cwd| !cwd.current_path_matches())
    {
        state.fail_static(
            DiagnosticPhase::ConfigApply,
            DiagnosticFailureClass::Config,
            "smoke.fallback_cwd_drift",
            "Fallback smoke cwd identity changed before host spawn",
            false,
        );
        drop(registry);
        drop(run_guard);
        drop(lease);
        return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
            .await;
    }

    // The absolute deadline already covers provenance and recovery. Cleanup has its own short bounded
    // grace so a timeout can still reap ownership.
    let observer_dyn: Arc<dyn bridge_core::ports::DiagnosticObserver> = state.observer.clone();
    let resolved = match resolve_once(registry.as_ref(), &args.agent, observer_dyn, deadline).await
    {
        ResolveOnce::TimedOut => {
            state.artifact.attempt.timed_out = true;
            state.fail_static(
                DiagnosticPhase::Resolve,
                DiagnosticFailureClass::Timeout,
                "smoke.resolve_timeout",
                "Smoke agent resolution timed out",
                false,
            );
            registry.invalidate(&args.agent).await;
            if run_guard.is_some() {
                state.artifact.cleanup = CleanupRecord::ordinary_pre_spawn_failure();
            }
            drop(registry);
            drop(run_guard);
            drop(lease);
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
        ResolveOnce::Failed(error) => {
            state.artifact.attempt.timed_out = is_timeout_failure(&error);
            state.fail_error(&error, DiagnosticPhase::Resolve, false);
            if run_guard.is_some() {
                state.artifact.cleanup = CleanupRecord::ordinary_pre_spawn_failure();
            }
            drop(registry);
            drop(run_guard);
            drop(lease);
            return finalize_smoke_with_history(history_guard, state, args.include_redacted_stderr)
                .await;
        }
        ResolveOnce::Resolved(resolved) => resolved,
    };

    let backend = smoke_resolved_backend(Arc::clone(&resolved.backend));
    let session = SessionId::parse(state.artifact.session.id.clone())
        .expect("generated non-empty smoke session id");
    let rich = Arc::new(SmokeRichSink::default());
    let result = execute_one(
        Arc::clone(&backend),
        &session,
        &spec,
        Arc::clone(&state.observer),
        rich,
        Some(&mut history_guard),
        &mut state.accounting,
        deadline,
        pinned_session_cwd.as_ref(),
    )
    .await;
    let failed = apply_execute_result(&mut state, result);
    attach_redacted_output_preview(
        &mut state.artifact.turn,
        args.include_redacted_output_preview,
        &artifact_redactor,
    );
    if let Some(target) = state.artifact.target.as_mut() {
        target.model_catalog = Some(model_catalog_record(
            backend.session_catalog(&session),
            &artifact_redactor,
        ));
    }

    let cleanup = cleanup_backend(
        backend,
        &session,
        Arc::clone(&state.observer),
        failed,
        run_guard.is_some(),
    )
    .await;
    apply_cleanup_outcome(&mut state, failed, cleanup);
    drop(resolved);
    drop(registry);
    drop(run_guard);
    drop(lease);
    let outcome = if state.artifact.success {
        "completed"
    } else {
        "failed"
    };
    let cleanup_disposition = cleanup_disposition(&state.artifact.cleanup);
    if let Err(error) = history_guard
        .finish_with_completeness(
            outcome,
            state.artifact.turn.terminal_state,
            !state.artifact.success,
            cleanup_disposition,
            false,
        )
        .await
    {
        state.artifact.success = false;
        let accepted = state.artifact.attempt.prompt_may_have_been_accepted;
        if state.failure.is_none() {
            state.fail_static(
                DiagnosticPhase::Teardown,
                DiagnosticFailureClass::Persistence,
                "smoke.durable_evidence_unavailable",
                "Smoke terminal evidence could not be persisted",
                accepted,
            );
        }
        tracing::warn!(
            reason = error.client_message(),
            "smoke terminal evidence unavailable"
        );
    }
    state.finalize(args.include_redacted_stderr).await
}

fn prepare_artifact_file(out: Option<&Path>, config: &Path) -> Result<Option<File>, BoxError> {
    out.map(|path| {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(path).map_err(|error| -> BoxError {
            format!(
                "smoke: cannot open artifact {} before attempt: {error}",
                path.display()
            )
            .into()
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let (Ok(config), Ok(artifact)) = (std::fs::metadata(config), file.metadata()) {
                if config.dev() == artifact.dev() && config.ino() == artifact.ino() {
                    return Err("smoke: --out must not alias --config".into());
                }
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| -> BoxError {
                    format!(
                        "smoke: cannot restrict artifact {} before attempt: {error}",
                        path.display()
                    )
                    .into()
                })?;
        }
        #[cfg(not(unix))]
        {
            if artifact_aliases_config(config, path) {
                return Err("smoke: --out must not alias --config".into());
            }
        }
        Ok(file)
    })
    .transpose()
}

fn artifact_aliases_config(config: &Path, artifact: &Path) -> bool {
    if lexical_absolute(config)
        .zip(lexical_absolute(artifact))
        .is_some_and(|(config, artifact)| config == artifact)
    {
        return true;
    }
    if let (Ok(config), Ok(artifact)) = (
        std::fs::canonicalize(config),
        std::fs::canonicalize(artifact),
    ) {
        if config == artifact {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(config), Ok(artifact)) = (std::fs::metadata(config), std::fs::metadata(artifact))
        {
            return config.dev() == artifact.dev() && config.ino() == artifact.ino();
        }
    }
    false
}

fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }
    Some(normalized)
}

fn write_artifact(artifact: &SmokeArtifactV2, out: Option<&mut File>) -> Result<(), BoxError> {
    match out {
        Some(file) => {
            serde_json::to_writer_pretty(&mut *file, artifact)?;
            file.write_all(b"\n")?;
            file.flush()?;
        }
        None => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            serde_json::to_writer_pretty(&mut lock, artifact)?;
            lock.write_all(b"\n")?;
            lock.flush()?;
        }
    }
    Ok(())
}

pub(crate) async fn smoke_cmd(args: &[String]) -> Result<(), BoxError> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        println!("{SMOKE_USAGE}");
        return Ok(());
    }
    let args = parse_args(args)?;
    crate::compatibility::close_inherited_compatibility_executable(
        args.internal_compat_executable_fd,
    )?;
    if args
        .out
        .as_deref()
        .is_some_and(|out| artifact_aliases_config(&args.config, out))
    {
        return Err("smoke: --out must not alias --config".into());
    }
    // Prove the selected evidence destination is writable before a provider process/request can exist.
    let mut artifact_file = prepare_artifact_file(args.out.as_deref(), &args.config)?;
    crate::compatibility::close_inherited_compatibility_scratch(
        args.internal_compat_scratch_fd,
        args.out.as_deref(),
    )?;
    bridge_observ::init_stderr();
    let artifact = run_attempt(&args).await;
    let success = artifact.success;
    write_artifact(&artifact, artifact_file.as_mut())?;
    if success {
        Ok(())
    } else {
        Err("smoke: attempt failed; inspect the emitted artifact".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_core::diagnostics::{StderrRedaction, StderrScope};
    use bridge_core::ports::BackendStream;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::Instant;

    #[derive(Clone, Copy)]
    enum Behavior {
        Exact,
        Whitespace,
        NoTerminal,
        Wrong,
        Tool,
        Permission,
        Cancelled,
        Refusal,
        Empty,
        Silent,
        InvalidThenValidUsage,
        ValidThenInvalidUsage,
        InvalidThenValidUsageThenBackendError,
        ValidThenInvalidUsageThenBackendError,
        ConfigFailure,
        PromptFailure,
    }

    struct FakeBackend {
        behavior: Behavior,
        configure_calls: AtomicUsize,
        prompt_calls: AtomicUsize,
        cancel_calls: AtomicUsize,
        release_calls: AtomicUsize,
        retire_calls: AtomicUsize,
        release_disposition: bridge_core::ports::BackendCleanupDispositionV1,
        hanging_release: bool,
        failing_release: bool,
        release_failure_accepted: bool,
        configure_block: Option<Duration>,
        prompt_block: Option<Duration>,
        prompts: Mutex<Vec<String>>,
        catalog: Mutex<Option<AgentCaps>>,
        cwd_swap: Mutex<Option<(PathBuf, PathBuf, PathBuf)>>,
    }

    impl FakeBackend {
        fn new(behavior: Behavior) -> Self {
            Self {
                behavior,
                configure_calls: AtomicUsize::new(0),
                prompt_calls: AtomicUsize::new(0),
                cancel_calls: AtomicUsize::new(0),
                release_calls: AtomicUsize::new(0),
                retire_calls: AtomicUsize::new(0),
                release_disposition: bridge_core::ports::BackendCleanupDispositionV1::Complete,
                hanging_release: false,
                failing_release: false,
                release_failure_accepted: true,
                configure_block: None,
                prompt_block: None,
                prompts: Mutex::new(Vec::new()),
                catalog: Mutex::new(None),
                cwd_swap: Mutex::new(None),
            }
        }

        fn with_hanging_release(mut self) -> Self {
            self.hanging_release = true;
            self
        }

        fn with_release_disposition(
            mut self,
            disposition: bridge_core::ports::BackendCleanupDispositionV1,
        ) -> Self {
            self.release_disposition = disposition;
            self
        }

        fn with_unaccepted_failing_release(mut self) -> Self {
            self.failing_release = true;
            self.release_failure_accepted = false;
            self
        }

        fn with_blocking_configure(mut self, duration: Duration) -> Self {
            self.configure_block = Some(duration);
            self
        }

        fn with_blocking_prompt(mut self, duration: Duration) -> Self {
            self.prompt_block = Some(duration);
            self
        }

        fn with_catalog(self, catalog: AgentCaps) -> Self {
            *self.catalog.lock().unwrap() = Some(catalog);
            self
        }

        fn with_cwd_swap(self, planned: PathBuf, moved: PathBuf, replacement: PathBuf) -> Self {
            *self.cwd_swap.lock().unwrap() = Some((planned, moved, replacement));
            self
        }
    }

    #[async_trait::async_trait]
    impl AgentBackend for FakeBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            unreachable!("smoke always supplies both observer channels")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            self.prompt_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(duration) = self.prompt_block {
                std::thread::sleep(duration);
            }
            self.prompts
                .lock()
                .unwrap()
                .push(parts.into_iter().map(|part| part.text).collect());
            if matches!(self.behavior, Behavior::PromptFailure) {
                return Err(BridgeError::FrameError);
            }
            let stream: BackendStream = match self.behavior {
                Behavior::Exact => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("PONG".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::Whitespace => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("  PONG\n".into())),
                    Ok(Update::Done {
                        stop_reason: "stop".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::NoTerminal => {
                    Box::pin(futures::stream::iter(vec![Ok(Update::Text("PONG".into()))]))
                }
                Behavior::Wrong => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("not pong".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::Tool => {
                    observers
                        .rich
                        .expect("smoke rich observer")
                        .record(OrchEventKind::ToolCall {
                            tool_call_id: "opaque".into(),
                            title: "tool".into(),
                            kind: "other".into(),
                            status: "pending".into(),
                            locations: Vec::new(),
                            content: None,
                        });
                    Box::pin(futures::stream::iter(vec![
                        Ok(Update::Text("PONG".into())),
                        Ok(Update::Done {
                            stop_reason: "end_turn".into(),
                            prefix_attestation: Default::default(),
                        }),
                    ]))
                }
                Behavior::Permission => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Permission(PermissionRequest::read())),
                    Ok(Update::Text("PONG".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::Cancelled => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("PONG".into())),
                    Ok(Update::Done {
                        stop_reason: "cancelled".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::Refusal => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("PONG".into())),
                    Ok(Update::Done {
                        stop_reason: "refusal".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::Empty => Box::pin(futures::stream::empty()),
                Behavior::Silent => Box::pin(futures::stream::pending()),
                Behavior::InvalidThenValidUsage => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Usage(UsageSnapshot {
                        cost: Some(bridge_core::orch::UsageCost {
                            amount: -0.01,
                            currency: "USD".into(),
                        }),
                        ..UsageSnapshot::default()
                    })),
                    Ok(Update::Usage(UsageSnapshot {
                        cost: Some(bridge_core::orch::UsageCost {
                            amount: 0.01,
                            currency: "USD".into(),
                        }),
                        ..UsageSnapshot::default()
                    })),
                    Ok(Update::Text("PONG".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::ValidThenInvalidUsage => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Usage(UsageSnapshot {
                        cost: Some(bridge_core::orch::UsageCost {
                            amount: 0.01,
                            currency: "USD".into(),
                        }),
                        ..UsageSnapshot::default()
                    })),
                    Ok(Update::Usage(UsageSnapshot {
                        cost: Some(bridge_core::orch::UsageCost {
                            amount: -0.01,
                            currency: "USD".into(),
                        }),
                        ..UsageSnapshot::default()
                    })),
                    Ok(Update::Text("PONG".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])),
                Behavior::InvalidThenValidUsageThenBackendError => {
                    Box::pin(futures::stream::iter(vec![
                        Ok(Update::Usage(UsageSnapshot {
                            cost: Some(bridge_core::orch::UsageCost {
                                amount: -0.01,
                                currency: "USD".into(),
                            }),
                            ..UsageSnapshot::default()
                        })),
                        Ok(Update::Usage(UsageSnapshot {
                            cost: Some(bridge_core::orch::UsageCost {
                                amount: 0.01,
                                currency: "USD".into(),
                            }),
                            ..UsageSnapshot::default()
                        })),
                        Err(BridgeError::FrameError),
                    ]))
                }
                Behavior::ValidThenInvalidUsageThenBackendError => {
                    Box::pin(futures::stream::iter(vec![
                        Ok(Update::Usage(UsageSnapshot {
                            cost: Some(bridge_core::orch::UsageCost {
                                amount: 0.01,
                                currency: "USD".into(),
                            }),
                            ..UsageSnapshot::default()
                        })),
                        Ok(Update::Usage(UsageSnapshot {
                            cost: Some(bridge_core::orch::UsageCost {
                                amount: -0.01,
                                currency: "USD".into(),
                            }),
                            ..UsageSnapshot::default()
                        })),
                        Err(BridgeError::FrameError),
                    ]))
                }
                Behavior::ConfigFailure => unreachable!("configure rejects first"),
                Behavior::PromptFailure => unreachable!("prompt rejects before stream"),
            };
            Ok(stream)
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn release_session_observed(
            &self,
            _session: &SessionId,
            _observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            self.catalog.lock().unwrap().take();
            if self.hanging_release {
                futures::future::pending::<()>().await;
            }
            if self.failing_release {
                Err(BridgeError::agent_failure(static_failure(
                    DiagnosticPhase::Teardown,
                    DiagnosticFailureClass::Transport,
                    "smoke.test_teardown",
                    "Teardown failed",
                    self.release_failure_accepted,
                )))
            } else {
                Ok(self.release_disposition)
            }
        }

        async fn retire(&self) -> Result<(), BridgeError> {
            self.retire_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn configure_session(
            &self,
            _session: &SessionId,
            _spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            self.configure_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(duration) = self.configure_block {
                std::thread::sleep(duration);
            }
            if let Some((planned, moved, replacement)) = self.cwd_swap.lock().unwrap().take() {
                fs::rename(&planned, &moved).unwrap();
                fs::rename(&replacement, &planned).unwrap();
            }
            if matches!(self.behavior, Behavior::ConfigFailure) {
                Err(BridgeError::ModelNotAvailable)
            } else {
                Ok(())
            }
        }

        fn session_catalog(&self, _session: &SessionId) -> Option<AgentCaps> {
            self.catalog.lock().unwrap().clone()
        }

        async fn release_session_checked(
            &self,
            _session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.catalog.lock().unwrap().take();
            Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
        }
    }

    #[derive(Default)]
    struct WorkflowLifecycleObserver {
        started: AtomicUsize,
        finished: AtomicUsize,
        stopped: AtomicUsize,
    }

    impl bridge_core::ports::Observer for WorkflowLifecycleObserver {
        fn record(&self, _event: &bridge_core::ports::ObsEvent<'_>) {}

        fn record_workflow(&self, event: &bridge_core::ports::WorkflowObsEvent<'_>) {
            match event {
                bridge_core::ports::WorkflowObsEvent::Started { .. } => {
                    self.started.fetch_add(1, Ordering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::Finished { .. } => {
                    self.finished.fetch_add(1, Ordering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::Stopped { .. } => {
                    self.stopped.fetch_add(1, Ordering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { .. } => {}
            }
        }
    }

    fn args() -> SmokeArgs {
        SmokeArgs {
            agent: AgentId::parse("test").unwrap(),
            config: PathBuf::from("/tmp/config.toml"),
            model: None,
            effort: None,
            mode: None,
            session_cwd: None,
            timeout_secs: 1,
            include_redacted_stderr: false,
            include_redacted_output_preview: false,
            out: None,
            fallback_guard: None,
            internal_compat_executable_fd: None,
            internal_compat_scratch_fd: None,
        }
    }

    fn cli_args(extra: &[&str]) -> Vec<String> {
        let mut args = vec![
            "--agent".to_string(),
            "test".to_string(),
            "--config".to_string(),
            "/tmp/config.toml".to_string(),
            "--acknowledge-billable".to_string(),
        ];
        args.extend(extra.iter().map(|value| (*value).to_owned()));
        args
    }

    fn observer() -> Arc<InMemoryDiagnosticObserver> {
        Arc::new(InMemoryDiagnosticObserver::new(16).unwrap())
    }

    fn safe_catalog() -> AgentCaps {
        AgentCaps {
            current_model: Some("model-b".into()),
            models: vec!["model-a".into(), "model-b".into()],
            model_configurable: true,
            effort_levels: vec!["low".into(), "high".into()],
            modes: vec!["default".into(), "plan".into()],
            current_mode: Some("plan".into()),
            fork: false,
        }
    }

    #[tokio::test]
    async fn same_session_catalog_evidence_is_bounded_static_and_captured_before_cleanup() {
        let session = SessionId::parse("smoke-catalog").unwrap();
        let backend = FakeBackend::new(Behavior::Exact).with_catalog(safe_catalog());
        let redactor = DiagnosticRedactor::new(["exact-secret"]);
        assert_eq!(
            model_catalog_record(backend.session_catalog(&session), &redactor),
            ModelCatalogRecord::Available {
                current_model: Some("model-b".into()),
                models: vec!["model-a".into(), "model-b".into()],
                model_configurable: true,
                effort_levels: vec!["low".into(), "high".into()],
                modes: vec!["default".into(), "plan".into()],
                current_mode: Some("plan".into()),
            }
        );

        backend
            .release_session_observed(&session, observer())
            .await
            .unwrap();
        assert_eq!(
            model_catalog_record(backend.session_catalog(&session), &redactor),
            ModelCatalogRecord::Rejected {
                code: "catalog_unavailable"
            }
        );

        let mut unsafe_catalog = safe_catalog();
        unsafe_catalog.models.push("exact-secret".into());
        assert!(matches!(
            model_catalog_record(Some(unsafe_catalog), &redactor),
            ModelCatalogRecord::Rejected {
                code: "catalog_unavailable"
            }
        ));

        let mut controlled = safe_catalog();
        controlled.modes.push("unsafe\nmode".into());
        assert!(matches!(
            model_catalog_record(Some(controlled), &redactor),
            ModelCatalogRecord::Rejected {
                code: "catalog_unavailable"
            }
        ));

        let mut oversized = safe_catalog();
        oversized.models = (0..=MAX_CATALOG_ENTRIES)
            .map(|index| format!("model-{index}"))
            .collect();
        oversized.current_model = Some("model-0".into());
        assert!(matches!(
            model_catalog_record(Some(oversized), &redactor),
            ModelCatalogRecord::Rejected {
                code: "catalog_unavailable"
            }
        ));
    }

    async fn execute(behavior: Behavior, timeout: Duration) -> (Arc<FakeBackend>, DrainResult) {
        let backend = Arc::new(FakeBackend::new(behavior));
        let backend_dyn: Arc<dyn AgentBackend> = backend.clone();
        let result = execute_one(
            backend_dyn,
            &SessionId::parse("smoke-test").unwrap(),
            &SessionSpec::from_config(EffectiveConfig::default()),
            observer(),
            Arc::new(SmokeRichSink::default()),
            None,
            &mut None,
            tokio::time::Instant::now() + timeout,
            None,
        )
        .await;
        (backend, result)
    }

    #[tokio::test]
    async fn run_attempt_prompt_barrier_uses_real_registry_cleanup_and_finalization() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("history.sqlite");
        let config_path = dir.path().join("bridge.toml");
        drop(bridge_store::sqlite::SqliteStore::open_shared_history(&store_path).unwrap());

        let fault = rusqlite::Connection::open(&store_path).unwrap();
        fault
            .execute_batch(
                "CREATE TABLE smoke_barrier_audit (
                     terminal_writes INTEGER NOT NULL
                 );
                 INSERT INTO smoke_barrier_audit VALUES (0);
                 CREATE TRIGGER fail_smoke_prompt_barrier
                 BEFORE UPDATE OF prompt_acceptance ON workflow_attempt_summaries
                 WHEN NEW.prompt_acceptance = 'dispatch_uncertain'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected smoke prompt barrier failure');
                 END;
                 CREATE TRIGGER count_smoke_terminal_write
                 AFTER UPDATE OF terminal_json ON workflow_attempt_summaries
                 WHEN OLD.terminal_json IS NULL AND NEW.terminal_json IS NOT NULL
                 BEGIN
                     UPDATE smoke_barrier_audit
                     SET terminal_writes = terminal_writes + 1;
                 END;",
            )
            .unwrap();
        drop(fault);

        fs::write(
            &config_path,
            format!(
                "default = \"test\"\nallowed_cwd_root = {:?}\n\n\
                 [server]\naddr = \"127.0.0.1:0\"\n\n\
                 [registry]\nallowed_cmds = []\n\n\
                 [store]\npath = {:?}\n\n\
                 [[agents]]\nid = \"test\"\nkind = \"api\"\n\
                 base_url = \"http://127.0.0.1:9/v1\"\nmodel = \"fake-model\"\n",
                dir.path(),
                store_path,
            ),
        )
        .unwrap();
        crate::validate_registry_config_contents(&fs::read_to_string(&config_path).unwrap())
            .expect("run_attempt prompt-barrier fixture must be valid");

        let mut smoke_args = args();
        // Test persistence failure rather than racing the fixture's one-second default deadline.
        smoke_args.timeout_secs = 30;
        smoke_args.config = config_path;
        let lifecycle = Arc::new(WorkflowLifecycleObserver::default());
        let lifecycle_dyn: Arc<dyn bridge_core::ports::Observer> = lifecycle.clone();
        let artifact = TEST_WORKFLOW_OBSERVER
            .scope(lifecycle_dyn, run_attempt(&smoke_args))
            .await;

        assert!(!artifact.success);
        assert_eq!(artifact.turn.prompt_calls, 0);
        assert!(!artifact.attempt.prompt_may_have_been_accepted);
        assert_eq!(artifact.turn.terminal_state, "durable_evidence_failed");
        assert_eq!(
            artifact.diagnostics.failure.as_ref().unwrap()["code"],
            "smoke.durable_evidence_unavailable",
            "the real caller must preserve the prompt-barrier failure as primary"
        );
        assert_eq!(cleanup_disposition(&artifact.cleanup), "unknown");
        assert_eq!(artifact.cleanup.cancel, "completed");
        assert_eq!(artifact.cleanup.release, "completed");
        assert_eq!(artifact.cleanup.retire, "completed");
        assert_eq!(artifact.cleanup.run_scoped_backstop, "invoked_best_effort");

        assert_eq!(lifecycle.started.load(Ordering::SeqCst), 1);
        assert_eq!(lifecycle.finished.load(Ordering::SeqCst), 1);
        assert_eq!(lifecycle.stopped.load(Ordering::SeqCst), 0);

        let history =
            bridge_store::sqlite::SqliteStore::open_history_read_only(&store_path).unwrap();
        let row = history
            .attempt(&artifact.attempt.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.reservation.surface,
            bridge_core::workflow_history::ExecutionSurface::Smoke
        );
        let terminal = row.terminal.unwrap();
        assert_eq!(terminal.terminal_reason, "prompt_barrier_failed");
        assert_eq!(terminal.prompt_acceptance, "unknown");
        assert_eq!(terminal.cleanup_disposition, "unknown");

        let audit = rusqlite::Connection::open(&store_path).unwrap();
        let terminal_writes: i64 = audit
            .query_row(
                "SELECT terminal_writes FROM smoke_barrier_audit",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let attempts: i64 = audit
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(terminal_writes, 1);
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn run_attempt_prompt_barrier_persists_failed_cleanup_from_real_caller() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("history.sqlite");
        let config_path = dir.path().join("bridge.toml");
        drop(bridge_store::sqlite::SqliteStore::open_shared_history(&store_path).unwrap());

        let fault = rusqlite::Connection::open(&store_path).unwrap();
        fault
            .execute_batch(
                "CREATE TABLE smoke_barrier_audit (
                     terminal_writes INTEGER NOT NULL
                 );
                 INSERT INTO smoke_barrier_audit VALUES (0);
                 CREATE TRIGGER fail_smoke_prompt_barrier
                 BEFORE UPDATE OF prompt_acceptance ON workflow_attempt_summaries
                 WHEN NEW.prompt_acceptance = 'dispatch_uncertain'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected smoke prompt barrier failure');
                 END;
                 CREATE TRIGGER count_smoke_terminal_write
                 AFTER UPDATE OF terminal_json ON workflow_attempt_summaries
                 WHEN OLD.terminal_json IS NULL AND NEW.terminal_json IS NOT NULL
                 BEGIN
                     UPDATE smoke_barrier_audit
                     SET terminal_writes = terminal_writes + 1;
                 END;",
            )
            .unwrap();
        drop(fault);

        fs::write(
            &config_path,
            format!(
                "default = \"test\"\nallowed_cwd_root = {:?}\n\n\
                 [server]\naddr = \"127.0.0.1:0\"\n\n\
                 [registry]\nallowed_cmds = []\n\n\
                 [store]\npath = {:?}\n\n\
                 [[agents]]\nid = \"test\"\nkind = \"api\"\n\
                 base_url = \"http://127.0.0.1:9/v1\"\nmodel = \"fake-model\"\n",
                dir.path(),
                store_path,
            ),
        )
        .unwrap();
        crate::validate_registry_config_contents(&fs::read_to_string(&config_path).unwrap())
            .expect("run_attempt prompt-barrier fixture must be valid");

        let mut smoke_args = args();
        smoke_args.config = config_path;
        let lifecycle = Arc::new(WorkflowLifecycleObserver::default());
        let lifecycle_dyn: Arc<dyn bridge_core::ports::Observer> = lifecycle.clone();
        let backend = Arc::new(FakeBackend::new(Behavior::Exact).with_unaccepted_failing_release());
        let backend_dyn: Arc<dyn AgentBackend> = backend.clone();
        // Real config/provenance/SQLite work must reach the injected durable barrier
        // regardless of CPU scheduling. Keep the attempt clock frozen while driving
        // this one future; yielding keeps Tokio from auto-advancing to its timeout.
        tokio::time::pause();
        let attempt = TEST_WORKFLOW_OBSERVER.scope(
            lifecycle_dyn,
            TEST_RESOLVED_BACKEND.scope(backend_dyn, run_attempt(&smoke_args)),
        );
        tokio::pin!(attempt);
        let watchdog = std::time::Instant::now() + Duration::from_secs(60);
        let artifact = loop {
            if let std::task::Poll::Ready(artifact) = futures::poll!(&mut attempt) {
                break artifact;
            }
            assert!(
                std::time::Instant::now() < watchdog,
                "smoke attempt did not settle the injected prompt barrier within 60s"
            );
            tokio::task::yield_now().await;
        };

        assert!(!artifact.success);
        assert_eq!(artifact.turn.prompt_calls, 0);
        assert!(!artifact.attempt.prompt_may_have_been_accepted);
        assert_eq!(artifact.turn.terminal_state, "durable_evidence_failed");
        assert_eq!(
            artifact.diagnostics.failure.as_ref().unwrap()["code"],
            "smoke.durable_evidence_unavailable",
            "cleanup failure must remain secondary to the prompt barrier"
        );
        assert_eq!(cleanup_disposition(&artifact.cleanup), "failed");
        assert_eq!(artifact.cleanup.cancel, "completed");
        assert_eq!(artifact.cleanup.release, "failed");
        assert_eq!(artifact.cleanup.retire, "completed");
        assert_eq!(artifact.cleanup.run_scoped_backstop, "invoked_best_effort");
        assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.cancel_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.retire_calls.load(Ordering::SeqCst), 1);

        assert_eq!(lifecycle.started.load(Ordering::SeqCst), 1);
        assert_eq!(lifecycle.finished.load(Ordering::SeqCst), 1);
        assert_eq!(lifecycle.stopped.load(Ordering::SeqCst), 0);

        let history =
            bridge_store::sqlite::SqliteStore::open_history_read_only(&store_path).unwrap();
        let row = history
            .attempt(&artifact.attempt.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.reservation.surface,
            bridge_core::workflow_history::ExecutionSurface::Smoke
        );
        let terminal = row.terminal.unwrap();
        assert_eq!(terminal.terminal_reason, "prompt_barrier_failed");
        assert_eq!(terminal.prompt_acceptance, "unknown");
        assert_eq!(terminal.cleanup_disposition, "failed");
        assert!(terminal.degraded);
        assert!(!terminal.telemetry_complete);

        let audit = rusqlite::Connection::open(&store_path).unwrap();
        let terminal_writes: i64 = audit
            .query_row(
                "SELECT terminal_writes FROM smoke_barrier_audit",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let attempts: i64 = audit
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(terminal_writes, 1);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn acknowledgement_and_argument_validation_are_pure_and_strict() {
        let no_ack = vec![
            "--agent".into(),
            "test".into(),
            "--config".into(),
            "/definitely/not/read".into(),
        ];
        assert!(parse_args(&no_ack)
            .unwrap_err()
            .to_string()
            .contains("--acknowledge-billable"));

        for bad in [
            vec!["--timeout-secs", "0"],
            vec!["--timeout-secs", "901"],
            vec!["--timeout-secs", "NaN"],
            vec!["--effort", "turbo"],
            vec!["--model", ""],
            vec!["--mode", " padded "],
            vec!["--out", "-"],
            vec!["--unknown", "x"],
        ] {
            assert!(parse_args(&cli_args(&bad)).is_err(), "accepted {bad:?}");
        }
        assert_eq!(
            parse_args(&cli_args(&[])).unwrap().timeout_secs,
            DEFAULT_TIMEOUT_SECS
        );
        assert!(parse_args(&cli_args(&["--internal-compat-executable-fd", "9"])).is_err());
        assert!(parse_args(&cli_args(&[
            "--internal-compat-executable-fd",
            "2",
            "--internal-compat-scratch-fd",
            "10"
        ]))
        .is_err());
        let internal = parse_args(&cli_args(&[
            "--internal-compat-executable-fd",
            "9",
            "--internal-compat-scratch-fd",
            "10",
        ]));
        #[cfg(target_os = "linux")]
        assert!(internal.is_ok());
        #[cfg(not(target_os = "linux"))]
        assert!(internal.is_err());

        let digest = "0000000000000000000000000000000000000000000000000000000000000000";
        assert!(parse_args(&cli_args(&["--expected-config-sha256", digest])).is_err());
        assert!(parse_args(&cli_args(&[
            "--expected-config-sha256",
            digest,
            "--expected-executable-sha256",
            digest,
            "--expected-session-cwd",
            "/tmp",
            "--expected-session-cwd-device",
            "1",
            "--expected-session-cwd-inode",
            "2",
            "--expected-session-cwd-object-sha256",
            digest,
            "--expected-source-mount",
            "/tmp",
            "--expected-source-mount-device",
            "3",
            "--expected-source-mount-inode",
            "4",
            "--expected-source-mount-object-sha256",
            digest,
            "--fallback-source-agent",
            "source",
            "--require-host-fallback-eligible",
        ]))
        .is_err());
        let guarded = parse_args(&cli_args(&[
            "--session-cwd",
            "/tmp",
            "--expected-config-sha256",
            digest,
            "--expected-executable-sha256",
            digest,
            "--expected-session-cwd",
            "/tmp",
            "--expected-session-cwd-device",
            "1",
            "--expected-session-cwd-inode",
            "2",
            "--expected-session-cwd-object-sha256",
            digest,
            "--expected-source-mount",
            "/tmp",
            "--expected-source-mount-device",
            "3",
            "--expected-source-mount-inode",
            "4",
            "--expected-source-mount-object-sha256",
            digest,
            "--fallback-source-agent",
            "source",
            "--require-host-fallback-eligible",
        ]))
        .unwrap();
        assert!(guarded.fallback_guard.is_some());
        assert!(parse_args(&cli_args(&[
            "--session-cwd",
            "/tmp",
            "--expected-config-sha256",
            digest,
            "--expected-executable-sha256",
            digest,
            "--expected-session-cwd",
            "/tmp",
            "--expected-session-cwd-device",
            "not-a-device",
            "--expected-session-cwd-inode",
            "2",
            "--expected-session-cwd-object-sha256",
            digest,
            "--expected-source-mount",
            "/tmp",
            "--expected-source-mount-device",
            "3",
            "--expected-source-mount-inode",
            "4",
            "--expected-source-mount-object-sha256",
            digest,
            "--fallback-source-agent",
            "source",
            "--require-host-fallback-eligible",
        ]))
        .is_err());
        assert!(parse_args(&cli_args(&[
            "--session-cwd",
            "/tmp",
            "--expected-config-sha256",
            digest,
            "--expected-executable-sha256",
            digest,
            "--expected-session-cwd",
            "/tmp",
            "--expected-session-cwd-device",
            "1",
            "--expected-session-cwd-inode",
            "2",
            "--expected-session-cwd-object-sha256",
            "not-a-digest",
            "--expected-source-mount",
            "/tmp",
            "--expected-source-mount-device",
            "3",
            "--expected-source-mount-inode",
            "4",
            "--expected-source-mount-object-sha256",
            digest,
            "--fallback-source-agent",
            "source",
            "--require-host-fallback-eligible",
        ]))
        .is_err());
        assert!(parse_args(&cli_args(&[
            "--session-cwd",
            "/tmp",
            "--expected-config-sha256",
            digest,
            "--expected-executable-sha256",
            digest,
            "--expected-session-cwd",
            "/tmp",
            "--expected-session-cwd-device",
            "1",
            "--expected-session-cwd-inode",
            "2",
            "--expected-session-cwd-object-sha256",
            digest,
            "--expected-source-mount",
            "/tmp",
            "--expected-source-mount-device",
            "3",
            "--expected-source-mount-inode",
            "4",
            "--expected-source-mount-object-sha256",
            "not-a-digest",
            "--fallback-source-agent",
            "source",
            "--require-host-fallback-eligible",
        ]))
        .is_err());

        let consumed_ack = vec![
            "--agent".into(),
            "test".into(),
            "--config".into(),
            "/tmp/config.toml".into(),
            "--model".into(),
            "--acknowledge-billable".into(),
        ];
        assert!(
            parse_args(&consumed_ack).is_err(),
            "an acknowledgement consumed as a value is not an acknowledgement flag"
        );
    }

    #[tokio::test]
    async fn accounting_preparation_and_configuration_share_the_smoke_deadline() {
        use bridge_core::task_store::TaskStore;
        for slow_preparation in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.sqlite");
            let store =
                Arc::new(bridge_store::sqlite::SqliteStore::open_shared_history(&path).unwrap());
            let mut accounting = AccountingV1::new(store);
            if slow_preparation {
                accounting.clock = Arc::new(|| {
                    std::thread::sleep(Duration::from_millis(100));
                    bridge_core::task_store::system_wall_now_ms()
                });
            }
            let mut state = ArtifactState::new(&args());
            let owner = bridge_core::ids::AttemptIdentity {
                execution_id: state.artifact.attempt.execution_id.clone(),
                attempt_id: state.artifact.attempt.attempt_id.clone(),
                ordinal: 0,
                parent_attempt_id: None,
            };
            let spec = SessionSpec {
                config: EffectiveConfig::default(),
                cwd: None,
            };
            let deadline = tokio::time::Instant::now()
                + if slow_preparation {
                    Duration::from_millis(25)
                } else {
                    Duration::from_secs(5)
                };
            let prepared = deadline_first(
                deadline,
                prepare_smoke_accounting(Some(&accounting), owner, &args().agent, &spec.config),
            )
            .await;
            if let DeadlineFirst::Completed(Ok(prepared)) = prepared {
                state.accounting = Some(prepared.into_attempt());
            } else {
                assert!(slow_preparation);
            }
            let backend = Arc::new(FakeBackend::new(Behavior::ConfigFailure));
            let result = execute_one(
                backend.clone(),
                &SessionId::parse("accounted-config").unwrap(),
                &spec,
                state.observer.clone(),
                Arc::new(SmokeRichSink::default()),
                None,
                &mut state.accounting,
                deadline,
                None,
            )
            .await;
            assert!(result.error.is_some());
            assert_eq!(result.turn.prompt_calls, 0);
            assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                backend.configure_calls.load(Ordering::SeqCst),
                usize::from(!slow_preparation)
            );
            apply_execute_result(&mut state, result);
            let artifact = state.finalize(false).await;
            assert!(!artifact.attempt.prompt_may_have_been_accepted);
            if !slow_preparation {
                let reopened =
                    bridge_store::sqlite::SqliteStore::open_history_read_only(&path).unwrap();
                let summary = reopened
                    .usage_summary_v1(&Default::default())
                    .await
                    .unwrap();
                let bucket = &summary.buckets[0];
                assert_eq!(
                    (bucket.attempted, bucket.dispatched, bucket.pending),
                    (1, 0, 0)
                );
            }
        }
    }

    #[tokio::test]
    async fn run_attempt_accounting_exhaustion_prevents_resolution_and_provider_work() {
        for fallback in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bridge.toml");
            fs::write(
                &path,
                format!(
                    "default = 'test'\n[store]\npath = {:?}\n[server]\n\
             [[agents]]\nid = 'test'\nkind = 'api'\nbase_url = 'http://127.0.0.1:9/v1'\n",
                    dir.path().join("history.sqlite"),
                ),
            )
            .unwrap();
            let mut smoke_args = args();
            smoke_args.config = path;
            smoke_args.timeout_secs = 1;
            if fallback {
                let cwd = crate::local_file::snapshot_directory(dir.path(), "test cwd").unwrap();
                smoke_args.fallback_guard = Some(FallbackSmokeGuard {
                    expected_config_sha256: crate::local_file::read_regular_file_bounded(
                        &smoke_args.config,
                        "test config",
                        MAX_CONFIG_BYTES,
                    )
                    .unwrap()
                    .sha256,
                    expected_executable_sha256: crate::local_file::read_regular_file_bounded(
                        &std::env::current_exe().unwrap(),
                        "test executable",
                        MAX_EXECUTABLE_BYTES,
                    )
                    .unwrap()
                    .sha256,
                    expected_session_cwd: cwd.canonical_cwd.clone(),
                    expected_session_cwd_identity: cwd.identity.clone(),
                    expected_source_mount: cwd.canonical_cwd,
                    expected_source_mount_identity: cwd.identity,
                    source_agent: smoke_args.agent.clone(),
                });
            }
            let clock: bridge_core::task_store::PersistenceClock = Arc::new(move || {
                // Synchronous persistence preparation completes after expiry in the same poll.
                if !fallback {
                    std::thread::sleep(Duration::from_millis(1100));
                }
                bridge_core::task_store::system_wall_now_ms()
            });
            let backend = Arc::new(FakeBackend::new(Behavior::Exact));
            let artifact = TEST_ACCOUNTING_CLOCK
                .scope(
                    clock,
                    TEST_RESOLVED_BACKEND.scope(
                        backend.clone() as Arc<dyn AgentBackend>,
                        run_attempt(&smoke_args),
                    ),
                )
                .await;
            assert_eq!(artifact.attempt.timed_out, !fallback);
            if fallback {
                assert_eq!(
                    artifact.diagnostics.failure.as_ref().unwrap()["code"],
                    "smoke.fallback_target_drift"
                );
            }
            assert_eq!(artifact.session.configure_calls, 0);
            assert_eq!(artifact.turn.prompt_calls, 0);
            assert!(!artifact.attempt.prompt_may_have_been_accepted);
            assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 0);
            assert!(!artifact
                .diagnostics
                .lifecycle
                .iter()
                .any(|event| event["transition"]["phase"] == "resolve"
                    && event["transition"]["status"] == "started"));
            use bridge_core::task_store::TaskStore;
            let store = bridge_store::sqlite::SqliteStore::open_history_read_only(
                &dir.path().join("history.sqlite"),
            )
            .unwrap();
            let summary = store.usage_summary_v1(&Default::default()).await.unwrap();
            let row = &summary.buckets[0];
            assert_eq!((row.attempted, row.dispatched, row.pending), (1, 0, 0));
        }
    }

    #[tokio::test]
    async fn expired_prompt_boundary_never_polls_the_inner_provider() {
        let backend = Arc::new(FakeBackend::new(Behavior::Exact));
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let boundary = SmokePromptBoundary {
            inner: backend.clone(),
            polled: polled.clone(),
            deadline: tokio::time::Instant::now(),
        };
        let result = boundary
            .prompt_with_observers(
                &SessionId::parse("expired-dispatch").unwrap(),
                vec![],
                BackendObservers::new(Arc::new(InMemoryDiagnosticObserver::new(8).unwrap()), None),
            )
            .await;
        assert!(matches!(result, Err(BridgeError::AgentTimedOut)));
        assert!(!polled.load(Ordering::Relaxed));
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn exact_pong_terminal_is_one_configure_and_one_fixed_prompt() {
        let (backend, result) = execute(Behavior::Exact, Duration::from_secs(1)).await;
        assert!(result.error.is_none());
        assert!(result.turn.exact_pong);
        assert_eq!(result.turn.terminal_state, "completed");
        assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompts.lock().unwrap().as_slice(), [FIXED_PROMPT]);
    }

    #[tokio::test]
    async fn earlier_invalid_usage_cost_is_not_erased_by_a_later_valid_snapshot() {
        let (_, result) = execute(Behavior::InvalidThenValidUsage, Duration::from_secs(1)).await;
        assert!(result.error.is_none());
        let usage = serde_json::to_value(result.turn.usage.unwrap()).unwrap();
        assert!(usage.get("cost").is_none());
        assert_eq!(
            usage.get("cost_rejected").and_then(Value::as_str),
            Some("negative_or_non_finite")
        );
    }

    #[tokio::test]
    async fn later_invalid_usage_cost_remains_rejected() {
        let (_, result) = execute(Behavior::ValidThenInvalidUsage, Duration::from_secs(1)).await;
        assert!(result.error.is_none());
        let usage = serde_json::to_value(result.turn.usage.unwrap()).unwrap();
        assert!(usage.get("cost").is_none());
        assert_eq!(
            usage.get("cost_rejected").and_then(Value::as_str),
            Some("negative_or_non_finite")
        );
    }

    #[tokio::test]
    async fn invalid_usage_cost_remains_rejected_on_backend_error_exit() {
        for behavior in [
            Behavior::InvalidThenValidUsageThenBackendError,
            Behavior::ValidThenInvalidUsageThenBackendError,
        ] {
            let (_, result) = execute(behavior, Duration::from_secs(1)).await;
            assert!(result.error.is_some());
            assert_eq!(result.turn.terminal_state, "backend_error");
            let usage = serde_json::to_value(result.turn.usage.unwrap()).unwrap();
            assert!(usage.get("cost").is_none());
            assert_eq!(
                usage.get("cost_rejected").and_then(Value::as_str),
                Some("negative_or_non_finite")
            );
        }
    }

    #[tokio::test]
    async fn protocol_whitespace_is_not_an_exact_pong() {
        let (_, whitespace) = execute(Behavior::Whitespace, Duration::from_secs(1)).await;
        assert!(whitespace.error.is_some());
        assert!(!whitespace.turn.exact_pong);

        for behavior in [
            Behavior::NoTerminal,
            Behavior::Wrong,
            Behavior::Tool,
            Behavior::Permission,
            Behavior::Cancelled,
            Behavior::Refusal,
            Behavior::Empty,
        ] {
            let (_, result) = execute(behavior, Duration::from_secs(1)).await;
            assert!(result.error.is_some());
        }
    }

    #[tokio::test]
    async fn terminal_contract_failures_keep_specific_static_classification() {
        for (behavior, code, class) in [
            (
                Behavior::Tool,
                "smoke.tool_attempt",
                DiagnosticFailureClass::Protocol,
            ),
            (
                Behavior::Permission,
                "smoke.permission_update",
                DiagnosticFailureClass::Protocol,
            ),
            (
                Behavior::Cancelled,
                "smoke.cancelled",
                DiagnosticFailureClass::Canceled,
            ),
            (
                Behavior::NoTerminal,
                "smoke.missing_terminal",
                DiagnosticFailureClass::Protocol,
            ),
            (
                Behavior::Wrong,
                "smoke.not_exact_pong",
                DiagnosticFailureClass::Protocol,
            ),
            (
                Behavior::Refusal,
                "smoke.non_success_terminal",
                DiagnosticFailureClass::Protocol,
            ),
        ] {
            let (_, result) = execute(behavior, Duration::from_secs(1)).await;
            let error = result.error.as_ref().expect("terminal case must fail");
            let mut state = ArtifactState::new(&args());
            state.artifact.turn = result.turn;
            state.fail_turn_error(error, DiagnosticPhase::PromptFinish, true);
            let diagnostic = state.failure.as_ref().unwrap();
            assert_eq!(diagnostic.code().as_str(), code);
            assert_eq!(diagnostic.class(), class);
        }
    }

    #[tokio::test]
    async fn config_rejection_never_calls_prompt() {
        let (backend, result) = execute(Behavior::ConfigFailure, Duration::from_secs(1)).await;
        assert!(matches!(result.error, Some(BridgeError::ModelNotAvailable)));
        assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.turn.prompt_calls, 0);
    }

    #[tokio::test]
    async fn fallback_cwd_replacement_during_configure_blocks_prompt_and_keeps_pinned_object() {
        let dir = tempfile::tempdir().unwrap();
        let planned = dir.path().join("planned");
        let moved = dir.path().join("planned-moved");
        let replacement = dir.path().join("replacement");
        fs::create_dir(&planned).unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::write(planned.join("original-marker"), b"original").unwrap();
        fs::write(replacement.join("replacement-marker"), b"replacement").unwrap();
        let snapshot = crate::local_file::snapshot_directory(&planned, "test cwd").unwrap();
        let pin = crate::local_file::PinnedDirectory::open(
            &planned,
            &snapshot.canonical_cwd,
            &snapshot.identity,
            "test cwd",
        )
        .unwrap();
        let backend = Arc::new(FakeBackend::new(Behavior::Exact).with_cwd_swap(
            planned.clone(),
            moved.clone(),
            replacement,
        ));
        let backend_dyn: Arc<dyn AgentBackend> = backend.clone();
        let result = execute_one(
            backend_dyn,
            &SessionId::parse("smoke-cwd-swap").unwrap(),
            &SessionSpec {
                config: EffectiveConfig::default(),
                cwd: None,
            },
            observer(),
            Arc::new(SmokeRichSink::default()),
            None,
            &mut None,
            tokio::time::Instant::now() + Duration::from_secs(1),
            Some(&pin),
        )
        .await;

        assert!(result.error.is_none());
        let diagnostic = result
            .static_failure
            .expect("cwd drift must produce a structured failure");
        assert_eq!(diagnostic.code().as_str(), "smoke.fallback_cwd_drift");
        assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 0);
        assert!(moved.join("original-marker").is_file());
        assert!(planned.join("replacement-marker").is_file());
    }

    #[tokio::test]
    async fn legacy_prompt_construction_failure_stays_at_prompt_start() {
        let (backend, result) = execute(Behavior::PromptFailure, Duration::from_secs(1)).await;
        assert!(matches!(result.error, Some(BridgeError::FrameError)));
        assert_eq!(result.turn.terminal_state, "prompt_failed");
        assert_eq!(
            turn_failure_phase(&result.turn),
            DiagnosticPhase::PromptStart
        );
        assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn silent_backend_is_bounded_by_the_single_deadline() {
        let started = Instant::now();
        let (backend, result) = execute(Behavior::Silent, Duration::from_millis(25)).await;
        assert!(matches!(result.error, Some(BridgeError::AgentTimedOut)));
        assert_eq!(result.turn.terminal_state, "timeout");
        assert_eq!(backend.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.prompt_calls.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn absolute_deadline_wins_before_each_execute_stage_is_polled() {
        let session = SessionId::parse("deadline-stage-test").unwrap();
        let spec = SessionSpec::from_config(EffectiveConfig::default());

        let expired = Arc::new(FakeBackend::new(Behavior::Exact));
        let expired_result = execute_one(
            expired.clone(),
            &session,
            &spec,
            observer(),
            Arc::new(SmokeRichSink::default()),
            None,
            &mut None,
            tokio::time::Instant::now() - Duration::from_millis(1),
            None,
        )
        .await;
        assert!(
            matches!(expired_result.error, Some(BridgeError::AgentTimedOut)),
            "error={:?} terminal={} configure_calls={} prompt_calls={}",
            expired_result.error,
            expired_result.turn.terminal_state,
            expired.configure_calls.load(Ordering::SeqCst),
            expired.prompt_calls.load(Ordering::SeqCst)
        );
        assert_eq!(expired_result.turn.terminal_state, "timeout");
        assert_eq!(expired_result.configure_calls, 0);
        assert_eq!(
            expired_result.deadline_timeout,
            Some(DeadlineTimeoutContext {
                failed_phase: DiagnosticPhase::ConfigApply,
                last_completed_phase: Some(DiagnosticPhase::Resolve),
                prompt_may_have_been_accepted: false,
            })
        );
        assert_eq!(expired.configure_calls.load(Ordering::SeqCst), 0);
        assert_eq!(expired.prompt_calls.load(Ordering::SeqCst), 0);
        let mut expired_state = ArtifactState::new(&args());
        assert!(apply_execute_result(&mut expired_state, expired_result));
        assert_eq!(expired_state.artifact.session.configure_calls, 0);
        assert_eq!(expired_state.artifact.turn.prompt_calls, 0);
        assert!(!expired_state.artifact.attempt.prompt_may_have_been_accepted);
        let expired_failure = expired_state.failure.as_ref().unwrap();
        assert_eq!(expired_failure.failed_phase(), DiagnosticPhase::ConfigApply);
        assert_eq!(
            expired_failure.last_completed_phase(),
            Some(DiagnosticPhase::Resolve)
        );

        let configure_crosses = Arc::new(
            FakeBackend::new(Behavior::Exact).with_blocking_configure(Duration::from_millis(250)),
        );
        let configure_result = execute_one(
            configure_crosses.clone(),
            &session,
            &spec,
            observer(),
            Arc::new(SmokeRichSink::default()),
            None,
            &mut None,
            tokio::time::Instant::now() + Duration::from_millis(100),
            None,
        )
        .await;
        assert!(matches!(
            configure_result.error,
            Some(BridgeError::AgentTimedOut)
        ));
        assert_eq!(configure_result.turn.terminal_state, "timeout");
        assert_eq!(configure_result.configure_calls, 1);
        assert_eq!(configure_result.turn.prompt_calls, 0);
        assert_eq!(
            configure_result.deadline_timeout,
            Some(DeadlineTimeoutContext {
                failed_phase: DiagnosticPhase::PromptStart,
                last_completed_phase: Some(DiagnosticPhase::ConfigApply),
                prompt_may_have_been_accepted: false,
            })
        );
        assert_eq!(configure_crosses.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(configure_crosses.prompt_calls.load(Ordering::SeqCst), 0);
        let mut configure_state = ArtifactState::new(&args());
        assert!(apply_execute_result(&mut configure_state, configure_result));
        assert_eq!(configure_state.artifact.session.configure_calls, 1);
        assert_eq!(configure_state.artifact.turn.prompt_calls, 0);
        assert!(
            !configure_state
                .artifact
                .attempt
                .prompt_may_have_been_accepted
        );
        let configure_failure = configure_state.failure.as_ref().unwrap();
        assert_eq!(
            configure_failure.failed_phase(),
            DiagnosticPhase::PromptStart
        );
        assert_eq!(
            configure_failure.last_completed_phase(),
            Some(DiagnosticPhase::ConfigApply)
        );

        let prompt_crosses = Arc::new(
            FakeBackend::new(Behavior::Exact).with_blocking_prompt(Duration::from_millis(250)),
        );
        let prompt_result = execute_one(
            prompt_crosses.clone(),
            &session,
            &spec,
            observer(),
            Arc::new(SmokeRichSink::default()),
            None,
            &mut None,
            tokio::time::Instant::now() + Duration::from_millis(100),
            None,
        )
        .await;
        assert!(matches!(
            prompt_result.error,
            Some(BridgeError::AgentTimedOut)
        ));
        assert_eq!(prompt_result.turn.terminal_state, "timeout");
        assert_eq!(prompt_result.configure_calls, 1);
        assert_eq!(prompt_result.turn.prompt_calls, 1);
        assert_eq!(
            prompt_result.deadline_timeout,
            Some(DeadlineTimeoutContext {
                failed_phase: DiagnosticPhase::PromptStream,
                last_completed_phase: Some(DiagnosticPhase::PromptStart),
                prompt_may_have_been_accepted: true,
            })
        );
        assert_eq!(prompt_crosses.configure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(prompt_crosses.prompt_calls.load(Ordering::SeqCst), 1);
        let mut prompt_state = ArtifactState::new(&args());
        assert!(apply_execute_result(&mut prompt_state, prompt_result));
        assert_eq!(prompt_state.artifact.session.configure_calls, 1);
        assert_eq!(prompt_state.artifact.turn.prompt_calls, 1);
        assert!(prompt_state.artifact.attempt.prompt_may_have_been_accepted);
        let prompt_failure = prompt_state.failure.as_ref().unwrap();
        assert_eq!(prompt_failure.failed_phase(), DiagnosticPhase::PromptStream);
        assert_eq!(
            prompt_failure.last_completed_phase(),
            Some(DiagnosticPhase::PromptStart)
        );
    }

    #[tokio::test]
    async fn cleanup_is_single_pass_and_uses_a_separate_bound() {
        let backend = Arc::new(FakeBackend::new(Behavior::Exact));
        let backend_dyn: Arc<dyn AgentBackend> = backend.clone();
        let outcome = cleanup_backend_until(
            backend_dyn,
            &SessionId::parse("cleanup").unwrap(),
            observer(),
            true,
            true,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await;
        assert!(outcome.error.is_none());
        assert_eq!(outcome.record.cancel, "completed");
        assert_eq!(outcome.record.release, "completed");
        assert_eq!(outcome.record.retire, "completed");
        assert_eq!(outcome.record.run_scoped_backstop, "invoked_best_effort");
        assert_eq!(backend.cancel_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.retire_calls.load(Ordering::SeqCst), 1);

        let hanging = Arc::new(FakeBackend::new(Behavior::Exact).with_hanging_release());
        let hanging_dyn: Arc<dyn AgentBackend> = hanging.clone();
        let started = Instant::now();
        let outcome = cleanup_backend_until(
            hanging_dyn,
            &SessionId::parse("cleanup-hang").unwrap(),
            observer(),
            true,
            true,
            tokio::time::Instant::now() + Duration::from_millis(25),
        )
        .await;
        assert!(matches!(outcome.error, Some(BridgeError::AgentTimedOut)));
        assert_eq!(outcome.record.cancel, "completed");
        assert_eq!(outcome.record.release, "timed_out");
        assert_eq!(outcome.record.retire, "completed");
        assert_eq!(hanging.cancel_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hanging.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hanging.retire_calls.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(1));

        let mut state = ArtifactState::new(&args());
        state.artifact.success = true;
        state.artifact.attempt.prompt_may_have_been_accepted = true;
        apply_cleanup_outcome(&mut state, false, outcome);
        assert_eq!(
            state.failure.as_ref().unwrap().code().as_str(),
            "smoke.cleanup_timeout"
        );
    }

    async fn assert_release_cleanup_wire(
        disposition: bridge_core::ports::BackendCleanupDispositionV1,
        expected_release: &str,
        expected_aggregate: &str,
    ) {
        let backend: Arc<dyn AgentBackend> =
            Arc::new(FakeBackend::new(Behavior::Exact).with_release_disposition(disposition));
        let outcome = cleanup_backend_until(
            backend,
            &SessionId::parse("typed-release-cleanup").unwrap(),
            observer(),
            false,
            false,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await;
        assert!(outcome.error.is_none());
        let wire = serde_json::to_value(&outcome.record).unwrap();
        assert_eq!(wire["release"], expected_release);
        assert_eq!(cleanup_disposition(&outcome.record), expected_aggregate);
    }

    #[tokio::test]
    async fn release_cleanup_serializes_unknown_protectively() {
        assert_release_cleanup_wire(
            bridge_core::ports::BackendCleanupDispositionV1::Unknown,
            "unknown",
            "unknown",
        )
        .await;
    }

    #[tokio::test]
    async fn release_cleanup_serializes_retained_protectively() {
        assert_release_cleanup_wire(
            bridge_core::ports::BackendCleanupDispositionV1::Retained,
            "retained",
            "unknown",
        )
        .await;
    }

    #[tokio::test]
    async fn release_cleanup_serializes_preserved_protectively() {
        assert_release_cleanup_wire(
            bridge_core::ports::BackendCleanupDispositionV1::Preserved,
            "preserved",
            "unknown",
        )
        .await;
    }

    #[tokio::test]
    async fn release_cleanup_serializes_exact_complete_as_completed() {
        assert_release_cleanup_wire(
            bridge_core::ports::BackendCleanupDispositionV1::Complete,
            "completed",
            "complete",
        )
        .await;
    }

    #[tokio::test]
    async fn guarded_cleanup_truthfully_records_no_run_scoped_backstop() {
        let backend: Arc<dyn AgentBackend> = Arc::new(FakeBackend::new(Behavior::Exact));
        let outcome = cleanup_backend_until(
            backend,
            &SessionId::parse("guarded-cleanup").unwrap(),
            observer(),
            false,
            false,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await;
        assert!(outcome.error.is_none());
        assert_eq!(outcome.record.run_scoped_backstop, "not_needed");
    }

    #[tokio::test]
    async fn cleanup_failure_turns_a_successful_turn_into_terminal_failure() {
        let backend = Arc::new(FakeBackend::new(Behavior::Exact).with_unaccepted_failing_release());
        let backend_dyn: Arc<dyn AgentBackend> = backend;
        let cleanup = cleanup_backend_until(
            backend_dyn,
            &SessionId::parse("cleanup-failure").unwrap(),
            observer(),
            false,
            true,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await;
        assert_eq!(cleanup.record.release, "failed");

        let mut state = ArtifactState::new(&args());
        state.artifact.success = true;
        state.artifact.attempt.prompt_may_have_been_accepted = true;
        apply_cleanup_outcome(&mut state, false, cleanup);
        assert!(!state.artifact.success);
        assert!(
            state.artifact.attempt.prompt_may_have_been_accepted,
            "a teardown-scoped false flag must never lower completed attempt acceptance"
        );
        assert_eq!(
            state.failure.as_ref().unwrap().code().as_str(),
            "smoke.test_teardown"
        );
    }

    #[tokio::test]
    async fn cleanup_failure_is_secondary_to_an_existing_primary_failure() {
        let backend = Arc::new(FakeBackend::new(Behavior::Exact).with_unaccepted_failing_release());
        let backend_dyn: Arc<dyn AgentBackend> = backend;
        let cleanup = cleanup_backend_until(
            backend_dyn,
            &SessionId::parse("cleanup-secondary").unwrap(),
            observer(),
            false,
            true,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await;

        let mut state = ArtifactState::new(&args());
        state.failure = Some(static_failure(
            DiagnosticPhase::PromptStream,
            DiagnosticFailureClass::Transport,
            "smoke.test_primary",
            "Primary failed",
            true,
        ));
        apply_cleanup_outcome(&mut state, true, cleanup);
        let failure = state.failure.as_ref().unwrap();
        assert_eq!(failure.code().as_str(), "smoke.test_primary");
        assert_eq!(
            failure.causes().first().map(String::as_str),
            Some("teardown.secondary")
        );
    }

    struct FakeLease;
    impl bridge_core::ports::Lease for FakeLease {}

    struct FakeRegistry {
        resolves: AtomicUsize,
        backend: Arc<dyn AgentBackend>,
        hang: bool,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for FakeRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            self.resolves.fetch_add(1, Ordering::SeqCst);
            if self.hang {
                futures::future::pending::<()>().await;
            }
            Ok(Resolved {
                entry: Arc::new(test_entry(id.as_str())),
                backend: Arc::clone(&self.backend),
                lease: Box::new(FakeLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("test").unwrap()
        }

        async fn apply(
            &self,
            _snapshot: bridge_core::domain::RegistrySnapshot,
        ) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<AgentId> {
            vec![self.default_id()]
        }
    }

    fn test_entry(id: &str) -> bridge_core::domain::AgentEntry {
        bridge_core::domain::AgentEntry {
            id: AgentId::parse(id).unwrap(),
            cmd: Some("fake".into()),
            base_url: None,
            api_key_env: None,
            args: Vec::new(),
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
            mcp: Vec::new(),
            mcp_delivery: Default::default(),
            auth_method: None,
            pre_authenticated: false,
            host_fallback_eligible: false,
            rename_new_sessions: false,
            name: None,
            description: None,
            tags: Vec::new(),
            version: None,
            extensions: Default::default(),
        }
    }

    #[tokio::test]
    async fn resolve_is_called_once_and_a_silent_resolve_is_bounded() {
        let backend: Arc<dyn AgentBackend> = Arc::new(FakeBackend::new(Behavior::Exact));
        let already_expired = FakeRegistry {
            resolves: AtomicUsize::new(0),
            backend: Arc::clone(&backend),
            hang: false,
        };
        let diagnostic: Arc<dyn bridge_core::ports::DiagnosticObserver> = observer();
        assert!(matches!(
            resolve_once(
                &already_expired,
                &AgentId::parse("test").unwrap(),
                diagnostic,
                tokio::time::Instant::now() - Duration::from_millis(1)
            )
            .await,
            ResolveOnce::TimedOut
        ));
        assert_eq!(
            already_expired.resolves.load(Ordering::SeqCst),
            0,
            "an expired deadline must win before the resolver receives its first poll"
        );

        let registry = FakeRegistry {
            resolves: AtomicUsize::new(0),
            backend: Arc::clone(&backend),
            hang: false,
        };
        let diagnostic: Arc<dyn bridge_core::ports::DiagnosticObserver> = observer();
        assert!(matches!(
            resolve_once(
                &registry,
                &AgentId::parse("test").unwrap(),
                diagnostic,
                tokio::time::Instant::now() + Duration::from_secs(1)
            )
            .await,
            ResolveOnce::Resolved(_)
        ));
        assert_eq!(registry.resolves.load(Ordering::SeqCst), 1);

        let hanging = FakeRegistry {
            resolves: AtomicUsize::new(0),
            backend,
            hang: true,
        };
        let diagnostic: Arc<dyn bridge_core::ports::DiagnosticObserver> = observer();
        assert!(matches!(
            resolve_once(
                &hanging,
                &AgentId::parse("test").unwrap(),
                diagnostic,
                tokio::time::Instant::now() + Duration::from_millis(25)
            )
            .await,
            ResolveOnce::TimedOut
        ));
        assert_eq!(hanging.resolves.load(Ordering::SeqCst), 1);
    }

    fn stderr_failure() -> FailureDiagnostic {
        FailureDiagnostic::build_static_code(
            FailureDiagnosticInput {
                failed_phase: DiagnosticPhase::PromptStream,
                last_completed_phase: Some(DiagnosticPhase::PromptStart),
                class: DiagnosticFailureClass::Transport,
                disposition: FailureDisposition::Fatal,
                code: String::new(),
                summary: "Transport failed".into(),
                causes: Vec::new(),
                stderr_observed: true,
                stderr_line_count: 2,
                stderr_scope: Some(StderrScope::Process),
                stderr_tail: Some(vec!["redacted one".into(), "redacted two".into()]),
                stderr_redaction: Some(StderrRedaction::BestEffort),
                retry_after_ms: None,
                reset_at_ms: None,
                prompt_may_have_been_accepted: true,
            },
            "smoke.test_transport",
            &DiagnosticRedactor::default(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn default_artifact_keeps_stderr_metadata_but_removes_all_text() {
        let mut state = ArtifactState::new(&args());
        state.failure = Some(stderr_failure());
        let value = serde_json::to_value(state.finalize(false).await).unwrap();
        let rendered = serde_json::to_string(&value).unwrap();
        assert!(rendered.contains("stderr_observed"));
        assert!(rendered.contains("stderr_line_count"));
        assert!(!rendered.contains("stderr_tail"));
        assert!(!rendered.contains("redacted one"));
        assert_eq!(value["diagnostics"]["stderr_text"], "excluded");

        let mut nested = serde_json::json!({"event": {"failure": {
            "stderr_tail": ["must disappear"], "stderr_redaction": "best_effort",
            "stderr_observed": true
        }}});
        strip_stderr_text(&mut nested);
        assert_eq!(nested["event"]["failure"]["stderr_observed"], true);
        assert!(nested["event"]["failure"].get("stderr_tail").is_none());
    }

    #[test]
    fn artifact_auth_ids_are_all_or_nothing_and_doctor_text_is_not_copied() {
        let secret = "configured-auth-secret";
        let mut entry = test_entry("test");
        entry.auth_method = Some(secret.into());
        entry.model = Some(secret.into());
        entry.mcp = vec![bridge_core::mcp::McpServerSpec {
            name: "secret-source".into(),
            command: "mcp".into(),
            args: Vec::new(),
            env: vec![("TOKEN".into(), secret.into())],
        }];
        let redactor = artifact_redactor(&entry, None);

        let auth = authentication_wire_value(&entry, None);
        let rendered = serde_json::to_string(&auth).unwrap();
        assert_eq!(auth["path"], "configured_method");
        assert_eq!(auth["method"]["state"], "redacted");
        assert!(!rendered.contains(secret));

        let mut no_key_api = test_entry("api");
        no_key_api.kind = AgentKind::Api;
        no_key_api.cmd = None;
        no_key_api.base_url = Some("http://127.0.0.1:1/v1".into());
        assert_eq!(
            serde_json::to_value(authentication(&no_key_api, &DiagnosticRedactor::default()))
                .unwrap()["path"],
            "not_applicable"
        );

        let snapshot = bridge_core::domain::RegistrySnapshot {
            billing_identities: vec![],
            default: AgentId::parse("test").unwrap(),
            entries: vec![entry],
            allowed_cmds: vec!["fake".into()],
        };
        let provenance =
            artifact_provenance(&snapshot, &AgentId::parse("test").unwrap(), &redactor);
        let rendered = serde_json::to_string(&provenance).unwrap();
        assert!(rendered.contains("authentication path recorded in target.authentication"));
        assert!(!rendered.contains(secret));
        assert!(provenance
            .iter()
            .all(|row| !row.detail.contains(secret) && !row.remedy.contains(secret)));

        let mut request_model = Some(secret.to_owned());
        sanitize_optional_artifact_text(&mut request_model, &redactor);
        assert!(!request_model.as_deref().unwrap().contains(secret));
        let effective = EffectiveConfig {
            model: Some(secret.into()),
            mode: Some(secret.into()),
            ..EffectiveConfig::default()
        };
        let effective = serde_json::to_string(&effective_record(&effective, &redactor)).unwrap();
        assert!(!effective.contains(secret));

        let mut injected = vec![doctor::CheckResult {
            check: "provenance:test:adapter".into(),
            status: doctor::CheckStatus::Warn,
            detail: format!("detail contains {secret}"),
            remedy: format!("remedy contains {secret}"),
        }];
        sanitize_provenance_rows(
            &mut injected,
            "provenance:test:auth",
            &DiagnosticRedactor::new([secret]),
        );
        assert!(!injected[0].detail.contains(secret));
        assert!(!injected[0].remedy.contains(secret));
    }

    #[tokio::test]
    async fn early_failure_artifact_redacts_selected_entry_credentials_from_request() {
        if std::env::var_os("A2A_BRIDGE_TEST_FRESH_SMOKE_HISTORY").is_none() {
            let platform = tempfile::tempdir().unwrap();
            let state_root = platform.path().join("missing").join("platform-state");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg(
                    "smoke::tests::early_failure_artifact_redacts_selected_entry_credentials_from_request",
                )
                .arg("--exact")
                .arg("--nocapture")
                .env_remove("HOME")
                .env_remove("XDG_STATE_HOME")
                .env("A2A_BRIDGE_STATE_DIR", &state_root)
                .env("A2A_BRIDGE_TEST_FRESH_SMOKE_HISTORY", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "fresh-root smoke secrecy regression failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                state_root.join("workflow-history.sqlite").is_file(),
                "the production no-store smoke path did not persist terminal evidence"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bridge.toml");
        let secret = "selected-entry-mcp-secret";
        fs::write(
            &config,
            format!(
                "default = \"test\"\nallowed_cwd_root = {:?}\n\n\
                 [registry]\nallowed_cmds = [\"/bin/false\"]\n\n\
                 [[agents]]\nid = \"test\"\ncmd = \"/bin/false\"\nauth_method = {secret:?}\nmcp_delivery = \"acp\"\n\n\
                 [[agents.mcp]]\nname = \"secret-source\"\ncommand = \"/bin/false\"\n\n\
                 [[agents.mcp.env]]\nname = \"TOKEN\"\nvalue = {secret:?}\n\n\
                 [server]\n",
                dir.path()
            ),
        )
        .unwrap();
        crate::validate_registry_config_contents(&fs::read_to_string(&config).unwrap())
            .expect("early-failure secrecy fixture must be valid");
        let mut args = args();
        args.config = config;
        args.model = Some(secret.into());
        args.mode = Some(secret.into());
        args.session_cwd = Some(dir.path().join("missing-repo"));

        let artifact = run_attempt(&args).await;
        let rendered = serde_json::to_string(&artifact).unwrap();

        assert_eq!(
            artifact.diagnostics.failure.as_ref().unwrap()["code"],
            "smoke.session_cwd"
        );
        assert!(
            !rendered.contains(secret),
            "early failure leaked selected-entry credential: {rendered}"
        );
        let history_path = bridge_store::sqlite::platform_history_path().unwrap();
        let history =
            bridge_store::sqlite::SqliteStore::open_history_read_only(&history_path).unwrap();
        let row = history
            .attempt(&artifact.attempt.attempt_id)
            .await
            .unwrap()
            .expect("the terminal smoke attempt must be durable");
        let terminal = row
            .terminal
            .as_ref()
            .expect("the early session-cwd refusal must be terminal");
        assert_eq!(terminal.outcome, "failed");
        assert_eq!(terminal.terminal_reason, "pre_effect_refusal");
        assert_eq!(terminal.prompt_acceptance, "not_dispatched");
        assert!(
            !serde_json::to_string(&row).unwrap().contains(secret),
            "durable terminal evidence leaked the selected-entry credential"
        );
    }

    #[tokio::test]
    async fn stderr_opt_in_is_bounded_and_labeled_best_effort() {
        let mut args = args();
        args.include_redacted_stderr = true;
        let mut state = ArtifactState::new(&args);
        state.failure = Some(stderr_failure());
        let value = serde_json::to_value(state.finalize(true).await).unwrap();
        assert_eq!(
            value["diagnostics"]["failure"]["stderr_tail"][0],
            "redacted one"
        );
        assert_eq!(value["diagnostics"]["stderr_text"], "best_effort");
    }

    #[tokio::test]
    async fn provider_limit_retry_metadata_survives_without_retrying() {
        let now = diagnostic_timestamp_ms();
        let diagnostic = FailureDiagnostic::build_at(
            FailureDiagnosticInput {
                failed_phase: DiagnosticPhase::PromptStream,
                last_completed_phase: Some(DiagnosticPhase::PromptStart),
                class: DiagnosticFailureClass::ProviderLimit,
                disposition: FailureDisposition::Fatal,
                code: "provider.limit".into(),
                summary: "Provider limit".into(),
                causes: Vec::new(),
                stderr_observed: false,
                stderr_line_count: 0,
                stderr_scope: None,
                stderr_tail: None,
                stderr_redaction: None,
                retry_after_ms: Some(1234),
                reset_at_ms: Some(now + 5000),
                prompt_may_have_been_accepted: true,
            },
            &DiagnosticRedactor::default(),
            now,
        )
        .unwrap();
        let mut state = ArtifactState::new(&args());
        state.fail_error(
            &BridgeError::agent_failure(diagnostic),
            DiagnosticPhase::PromptStream,
            true,
        );
        let value = serde_json::to_value(state.finalize(false).await).unwrap();
        assert_eq!(value["diagnostics"]["failure"]["retry_after_ms"], 1234);
        assert_eq!(value["diagnostics"]["failure"]["reset_at_ms"], now + 5000);
        assert_eq!(value["success"], false);
    }

    #[tokio::test]
    async fn smoke_config_failure_does_not_persist_untrusted_message() {
        let sentinel = "ordinary-config-sentinel-7f4d8ac2";
        let mut state = ArtifactState::new(&args());
        state.fail_error(
            &BridgeError::ConfigInvalid {
                reason: format!("container agent rejected {sentinel} at prompt_start"),
            },
            DiagnosticPhase::PromptStart,
            true,
        );

        let artifact = state.finalize(false).await;
        let failure = artifact.diagnostics.failure.expect("failure JSON");
        assert_eq!(failure["code"], "smoke.config");
        assert_eq!(failure["causes"], serde_json::json!([]));
        assert!(
            !serde_json::to_string(&failure).unwrap().contains(sentinel),
            "config failure persisted untrusted text: {failure:?}"
        );
    }

    #[test]
    fn structured_timeout_is_reflected_in_attempt_timeout_state() {
        let timeout = BridgeError::agent_failure(static_failure(
            DiagnosticPhase::PromptStream,
            DiagnosticFailureClass::Timeout,
            "smoke.test_timeout",
            "Timed out",
            true,
        ));
        let provider_limit = BridgeError::agent_failure(static_failure(
            DiagnosticPhase::PromptStream,
            DiagnosticFailureClass::ProviderLimit,
            "smoke.test_limit",
            "Provider limit",
            true,
        ));
        assert!(is_timeout_failure(&timeout));
        assert!(!is_timeout_failure(&provider_limit));
        let BridgeError::AgentFailure { diagnostic } = timeout else {
            unreachable!();
        };
        assert_eq!(
            diagnostic.last_completed_phase(),
            Some(DiagnosticPhase::PromptStart)
        );
    }

    #[test]
    fn usage_cost_preserves_safe_non_usd_currency_and_collapses_unsafe_labels() {
        let cad = smoke_usage_with_history(
            UsageSnapshot {
                cost: Some(bridge_core::orch::UsageCost {
                    amount: 1.25,
                    currency: "CAD".into(),
                }),
                ..UsageSnapshot::default()
            },
            false,
        );
        assert_eq!(cad.cost.unwrap().currency, "CAD");

        let unsafe_label = smoke_usage_with_history(
            UsageSnapshot {
                cost: Some(bridge_core::orch::UsageCost {
                    amount: 1.25,
                    currency: "USD\nsecret".into(),
                }),
                ..UsageSnapshot::default()
            },
            false,
        );
        assert_eq!(unsafe_label.cost.unwrap().currency, "unknown");
    }

    #[test]
    fn usage_cost_rejects_negative_and_nonfinite_amounts_visibly() {
        for amount in [-0.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let usage = smoke_usage_with_history(
                UsageSnapshot {
                    cost: Some(bridge_core::orch::UsageCost {
                        amount,
                        currency: "USD".into(),
                    }),
                    ..UsageSnapshot::default()
                },
                false,
            );
            let value = serde_json::to_value(usage).unwrap();
            assert!(value.get("cost").is_none());
            assert_eq!(
                value.get("cost_rejected").and_then(Value::as_str),
                Some("negative_or_non_finite")
            );
        }
    }

    #[tokio::test]
    async fn output_file_contains_one_machine_readable_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("smoke.json");
        let artifact = ArtifactState::new(&args()).finalize(false).await;
        let mut file = prepare_artifact_file(Some(&path), Path::new("/not-the-config"))
            .unwrap()
            .unwrap();
        #[cfg(unix)]
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        write_artifact(&artifact, Some(&mut file)).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert_eq!(value["cleanup"]["grace_timeout_secs"], CLEANUP_TIMEOUT_SECS);
        assert!(bytes.ends_with(b"\n"));
    }

    #[test]
    fn preexisting_output_is_refused_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("smoke.json");
        std::fs::write(&path, b"stale artifact").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let error = prepare_artifact_file(Some(&path), Path::new("/not-the-config"))
            .expect_err("an existing output path must be refused");

        assert!(error.to_string().contains("cannot open artifact"));
        assert_eq!(std::fs::read(&path).unwrap(), b"stale artifact");
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn parse_args_supports_and_deduplicates_redacted_output_preview_flag() {
        let parsed = parse_args(&cli_args(&["--include-redacted-output-preview"])).unwrap();
        assert!(parsed.include_redacted_output_preview);

        let err = parse_args(&cli_args(&[
            "--include-redacted-output-preview",
            "--include-redacted-output-preview",
        ]))
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("duplicate --include-redacted-output-preview"));
    }

    #[tokio::test]
    async fn drain_stream_omits_mismatch_diagnostics_on_exact_pong_and_populates_on_mismatch() {
        let rich = Arc::new(SmokeRichSink::default());
        let ok_stream = Box::pin(futures::stream::iter(vec![
            Ok(Update::Text("PONG".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]));
        let ok_res = drain_stream(ok_stream, Arc::clone(&rich)).await;
        assert!(ok_res.turn.exact_pong);
        assert!(ok_res.turn.text_chunk_count.is_none());
        assert!(ok_res.turn.final_answer_chunk_count.is_none());
        assert!(ok_res.turn.contains_pong.is_none());
        assert!(ok_res.turn.raw_output_preview.is_none());
        let ok_json = serde_json::to_value(&ok_res.turn).unwrap();
        assert!(ok_json.get("text_chunk_count").is_none());
        assert!(ok_json.get("contains_pong").is_none());

        let mismatch_stream = Box::pin(futures::stream::iter(vec![
            Ok(Update::Text("hook notice sk-secret-token-value ".into())),
            Ok(Update::FinalAnswer("PONG".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]));
        let mut mismatch_res = drain_stream(mismatch_stream, Arc::clone(&rich)).await;
        assert!(!mismatch_res.turn.exact_pong);
        assert_eq!(mismatch_res.turn.text_chunk_count, Some(1));
        assert_eq!(mismatch_res.turn.final_answer_chunk_count, Some(1));
        assert_eq!(mismatch_res.turn.contains_pong, Some(true));
        assert!(mismatch_res.turn.redacted_output_preview.is_none());

        let redactor = DiagnosticRedactor::new(["sk-secret-token-value".to_string()]);
        attach_redacted_output_preview(&mut mismatch_res.turn, true, &redactor);
        let preview = mismatch_res
            .turn
            .redacted_output_preview
            .as_deref()
            .expect("opt-in preview must be populated on mismatch");
        assert!(!preview.contains("sk-secret-token-value"));
        assert!(preview.contains("PONG"));
        assert_eq!(
            mismatch_res.turn.output_preview_redaction,
            Some("best_effort")
        );
    }

    #[tokio::test]
    async fn output_preview_redacts_secret_crossing_preview_boundary_and_tracks_split_pong() {
        let rich = Arc::new(SmokeRichSink::default());
        let secret = "opaque-boundary-credential-998877665544332211";
        let prefix = "x".repeat(MAX_OUTPUT_PREVIEW_BYTES - 10);
        let suffix = "y".repeat(900);
        let stream = Box::pin(futures::stream::iter(vec![
            Ok(Update::Text(format!("{prefix}{secret}{suffix}"))),
            Ok(Update::Text("PO".into())),
            Ok(Update::FinalAnswer("NG".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]));
        let mut res = drain_stream(stream, Arc::clone(&rich)).await;
        assert!(!res.turn.exact_pong);
        assert_eq!(res.turn.contains_pong, Some(true));
        assert_eq!(res.turn.text_chunk_count, Some(2));
        assert_eq!(res.turn.final_answer_chunk_count, Some(1));

        let redactor = DiagnosticRedactor::new([secret.to_string()]);
        attach_redacted_output_preview(&mut res.turn, true, &redactor);
        let preview = res
            .turn
            .redacted_output_preview
            .as_deref()
            .expect("preview should be redacted before 512-byte truncation");
        assert!(
            !preview.contains("opaque-boundary"),
            "partial secret leaked across preview boundary: {preview}"
        );
        assert!(preview.len() <= MAX_OUTPUT_PREVIEW_BYTES);

        // Completed empty mismatch still emits zero chunk counts and contains_pong=false.
        let empty_stream = Box::pin(futures::stream::iter(vec![Ok(Update::Done {
            stop_reason: "end_turn".into(),
            prefix_attestation: Default::default(),
        })]));
        let empty_res = drain_stream(empty_stream, Arc::clone(&rich)).await;
        assert!(!empty_res.turn.exact_pong);
        assert_eq!(empty_res.turn.text_chunk_count, Some(0));
        assert_eq!(empty_res.turn.final_answer_chunk_count, Some(0));
        assert_eq!(empty_res.turn.contains_pong, Some(false));

        // Clipped captures (> 4 KiB) fail closed even with 4,000+ newlines before a short secret
        // straddling the capture cutoff, so control-char stripping can never shift an unmatched
        // credential prefix into the 512-byte preview.
        let short_secret = "short-opaque-cred-1234567890";
        let clipped_payload = format!(
            "{}{short_secret}trailing",
            "\n".repeat(MAX_RAW_PREVIEW_CAPTURE_BYTES - 12)
        );
        let clipped_stream = Box::pin(futures::stream::iter(vec![
            Ok(Update::Text(clipped_payload)),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]));
        let mut clipped_res = drain_stream(clipped_stream, Arc::clone(&rich)).await;
        let clipped_redactor = DiagnosticRedactor::new([short_secret.to_string()]);
        attach_redacted_output_preview(&mut clipped_res.turn, true, &clipped_redactor);
        assert_eq!(clipped_res.turn.redacted_output_preview, None);
        assert_eq!(clipped_res.turn.output_preview_redaction, None);

        // Multi-line / newline-terminated known secrets are still redacted after control stripping.
        let multiline_secret = "pem-line-one\npem-line-two\n";
        let multiline_stream = Box::pin(futures::stream::iter(vec![
            Ok(Update::Text(format!("banner {multiline_secret} PONG"))),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]));
        let mut multiline_res = drain_stream(multiline_stream, rich).await;
        let multiline_redactor = DiagnosticRedactor::new([multiline_secret.to_string()]);
        attach_redacted_output_preview(&mut multiline_res.turn, true, &multiline_redactor);
        let multiline_preview = multiline_res
            .turn
            .redacted_output_preview
            .as_deref()
            .expect("non-truncated preview should be present");
        assert!(!multiline_preview.contains("pem-line-one"));
        assert!(!multiline_preview.contains("pem-line-two"));
    }
}
