// config.rs — TOML configuration for the a2a-bridge binary (spec §8, Task 15).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

// Staged admission API: workflow delivery is wired in the next slice.
#[allow(dead_code)]
pub(crate) mod skills;

use bridge_controller::merge::MergeConfig;
use bridge_controller::verify::VerifyConfig;
use bridge_core::attestation::HarvestSanitizationMode;
use bridge_core::domain::{AgentEntry, AgentKind, Effort, RegistrySnapshot};
use bridge_core::ids::AgentId;

/// Unified parse error covering TOML parse failures and missing env-var references.
#[derive(Debug)]
pub enum ConfigError {
    Toml(toml::de::Error),
    MissingEnvVar(String),
    /// Invalid registry config value (e.g. unknown effort level, empty agent id).
    /// Wired to main in Task 12.
    Registry(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Toml(e) => write!(f, "TOML parse error: {e}"),
            ConfigError::MissingEnvVar(v) => write!(f, "env var ${{{v}}} not set"),
            ConfigError::Registry(msg) => write!(f, "registry config: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::Toml(e) => Some(e),
            ConfigError::MissingEnvVar(_) | ConfigError::Registry(_) => None,
        }
    }
}

impl From<toml::de::Error> for ConfigError {
    fn from(e: toml::de::Error) -> Self {
        ConfigError::Toml(e)
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_addr")]
    pub addr: String,
    #[serde(default = "default_warm_idle_ttl_secs")]
    pub warm_idle_ttl_secs: u64,
    /// Retire an agent's shared adapter process (and every agent-side session/MCP child it holds)
    /// once no registry lease has used it for this long; the next request respawns it. 0 = never.
    #[serde(default = "default_adapter_idle_ttl_secs")]
    pub adapter_idle_ttl_secs: u64,
    /// Advisory pre-task warn when carried context usage >= this window fraction in (0,1]. None = off. [Slice 2]
    #[serde(default)]
    pub warm_usage_warn_fraction: Option<f64>,
    #[serde(default)]
    pub compact_summarize_timeout_secs: Option<u64>,
    #[serde(default)]
    pub permission_policy: Option<String>,
    #[serde(default)]
    pub permission_timeout_ms: Option<u64>,
    /// `a2a-bridge mcp`: on stdin EOF, let in-flight detached workflows finish for up to this
    /// many seconds before cancelling them. None = 900 (15 min); 0 = cancel immediately.
    /// SIGTERM/SIGINT during the grace shuts down immediately. After EOF nobody can answer a
    /// run blocked on client input (permission/elicitation), so such a run consumes the whole
    /// grace unless `permission_timeout_ms` bounds the wait.
    #[serde(default)]
    pub mcp_eof_grace_secs: Option<u64>,
    /// Optional environment variable holding a dedicated bearer token for `/admin/sessions`,
    /// `/admin/drain`, and `SessionList`. When set, `serve` fails closed at startup if the env
    /// var is unset/empty and requires exact constant-time bearer matching on all admin surfaces.
    #[serde(default)]
    pub admin_token_env: Option<String>,
}

/// Default `a2a-bridge mcp` stdin-EOF grace, in seconds.
const DEFAULT_MCP_EOF_GRACE_SECS: u64 = 15 * 60;

impl ServerConfig {
    /// Bounded drain `a2a-bridge mcp` allows in-flight workflows after stdin EOF.
    pub fn mcp_eof_grace(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.mcp_eof_grace_secs
                .unwrap_or(DEFAULT_MCP_EOF_GRACE_SECS),
        )
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreConfig {
    pub path: String,
    #[serde(default)]
    pub resume_attempt_cap: Option<u32>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityToml {
    pub provider_effect_key_file: String,
}

fn provider_effect_key_error(message: impl Into<String>) -> ConfigError {
    ConfigError::Registry(format!("provider-effect key custody: {}", message.into()))
}

fn path_is_at_or_below(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn path_is_in_repository(path: &Path) -> bool {
    path.ancestors().any(|ancestor| {
        ancestor.join(".git").exists()
            || (ancestor.join("HEAD").is_file()
                && ancestor.join("objects").is_dir()
                && ancestor.join("refs").is_dir())
    })
}

fn reject_provider_effect_key_aliases(
    canonical_path: &Path,
    forbidden_roots: &[PathBuf],
    forbidden_files: &[PathBuf],
) -> Result<(), ConfigError> {
    if path_is_in_repository(canonical_path) {
        return Err(provider_effect_key_error(
            "path must be outside every Git repository",
        ));
    }
    for root in forbidden_roots {
        if path_is_at_or_below(canonical_path, root)
            || std::fs::canonicalize(root)
                .ok()
                .is_some_and(|root| path_is_at_or_below(canonical_path, &root))
        {
            return Err(provider_effect_key_error(
                "path overlaps a forbidden projected or evidence root",
            ));
        }
    }
    for file in forbidden_files {
        if canonical_path == file
            || std::fs::canonicalize(file)
                .ok()
                .is_some_and(|file| canonical_path == file)
        {
            return Err(provider_effect_key_error(
                "path aliases a configured durable artifact",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn open_private_provider_effect_key_parent(
    path: &Path,
) -> Result<(std::fs::File, std::ffi::CString), ConfigError> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| provider_effect_key_error("path has no parent directory"))?;
    let canonical_parent = std::fs::canonicalize(parent)
        .map_err(|_| provider_effect_key_error("parent directory is unavailable"))?;
    if canonical_parent != parent {
        return Err(provider_effect_key_error(
            "path must use its absolute canonical spelling",
        ));
    }
    let metadata = std::fs::symlink_metadata(&canonical_parent)
        .map_err(|_| provider_effect_key_error("parent directory is unavailable"))?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(provider_effect_key_error(
            "parent must be an owner-private directory",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| provider_effect_key_error("path has no file name"))?;
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| provider_effect_key_error("file name contains a NUL byte"))?;
    let directory = std::fs::File::open(&canonical_parent)
        .map_err(|_| provider_effect_key_error("parent directory cannot be opened"))?;
    Ok((directory, name))
}

/// Open and load one existing provider-effect key after ordinary config
/// validation. `forbidden_roots` are containment boundaries (session,
/// evidence, output, allowed cwd, container mounts); `forbidden_files` are
/// exact durable artifacts such as the configured SQLite database.
#[cfg(unix)]
pub fn load_provider_effect_key_file(
    path: &Path,
    forbidden_roots: &[PathBuf],
    forbidden_files: &[PathBuf],
) -> Result<bridge_core::execution_policy::ProviderEffectKeyV1, ConfigError> {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::MetadataExt as _;

    let canonical = std::fs::canonicalize(path)
        .map_err(|_| provider_effect_key_error("file is unavailable"))?;
    if canonical != path {
        return Err(provider_effect_key_error(
            "path must use its absolute canonical spelling",
        ));
    }
    reject_provider_effect_key_aliases(&canonical, forbidden_roots, forbidden_files)?;
    let (directory, name) = open_private_provider_effect_key_parent(&canonical)?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(provider_effect_key_error(
            "file cannot be opened without following links",
        ));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let before = file
        .metadata()
        .map_err(|_| provider_effect_key_error("file metadata is unavailable"))?;
    if !before.is_file()
        || before.nlink() != 1
        || before.uid() != unsafe { libc::geteuid() }
        || before.mode() & 0o077 != 0
        || before.mode() & 0o400 == 0
        || before.len() != 32
    {
        return Err(provider_effect_key_error(
            "file must be one owner-readable, owner-only, 32-byte regular file",
        ));
    }
    let mut bytes = [0_u8; 32];
    file.read_exact(&mut bytes)
        .map_err(|_| provider_effect_key_error("file cannot be read completely"))?;
    let mut extra = [0_u8; 1];
    if file
        .read(&mut extra)
        .map_err(|_| provider_effect_key_error("file cannot be read completely"))?
        != 0
    {
        bytes.fill(0);
        return Err(provider_effect_key_error("file is not exactly 32 bytes"));
    }
    let after = file
        .metadata()
        .map_err(|_| provider_effect_key_error("file metadata is unavailable after read"))?;
    let current = std::fs::symlink_metadata(&canonical)
        .map_err(|_| provider_effect_key_error("file path changed during read"))?;
    if !current.file_type().is_file()
        || (
            before.dev(),
            before.ino(),
            before.mode(),
            before.nlink(),
            before.len(),
        ) != (
            after.dev(),
            after.ino(),
            after.mode(),
            after.nlink(),
            after.len(),
        )
        || (before.dev(), before.ino()) != (current.dev(), current.ino())
        || path_is_in_repository(&canonical)
    {
        bytes.fill(0);
        return Err(provider_effect_key_error(
            "file identity or custody changed during read",
        ));
    }
    let key = bridge_core::execution_policy::ProviderEffectKeyV1::from_bytes(bytes);
    bytes.fill(0);
    Ok(key)
}

#[cfg(not(unix))]
pub fn load_provider_effect_key_file(
    _path: &Path,
    _forbidden_roots: &[PathBuf],
    _forbidden_files: &[PathBuf],
) -> Result<bridge_core::execution_policy::ProviderEffectKeyV1, ConfigError> {
    Err(provider_effect_key_error(
        "this platform has no reviewed no-follow custody implementation",
    ))
}

#[cfg(unix)]
pub fn create_provider_effect_key_file(path: &Path) -> Result<(), ConfigError> {
    use ring::rand::SecureRandom as _;
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::MetadataExt as _;

    if !path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(provider_effect_key_error(
            "create path must be a normalized absolute path",
        ));
    }
    if path_is_in_repository(path) {
        return Err(provider_effect_key_error(
            "create path must be outside every Git repository",
        ));
    }
    let (directory, name) = open_private_provider_effect_key_parent(path)?;
    let mut bytes = [0_u8; 32];
    if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
        return Err(provider_effect_key_error("operating-system CSPRNG failed"));
    }
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if fd < 0 {
        bytes.fill(0);
        return Err(provider_effect_key_error(
            "destination already exists or cannot be created safely",
        ));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let create_result = (|| -> Result<(), ConfigError> {
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(provider_effect_key_error("cannot apply owner-only mode"));
        }
        file.write_all(&bytes)
            .map_err(|_| provider_effect_key_error("cannot write the complete key"))?;
        file.sync_all()
            .map_err(|_| provider_effect_key_error("cannot sync the key file"))?;
        let opened = file
            .metadata()
            .map_err(|_| provider_effect_key_error("created file metadata is unavailable"))?;
        let current = std::fs::symlink_metadata(path)
            .map_err(|_| provider_effect_key_error("created path is unavailable"))?;
        if !current.file_type().is_file()
            || opened.nlink() != 1
            || opened.uid() != unsafe { libc::geteuid() }
            || opened.mode() & 0o777 != 0o600
            || opened.len() != 32
            || (opened.dev(), opened.ino()) != (current.dev(), current.ino())
            || path_is_in_repository(path)
        {
            return Err(provider_effect_key_error(
                "created file failed its final custody check",
            ));
        }
        directory
            .sync_all()
            .map_err(|_| provider_effect_key_error("cannot sync the key directory"))?;
        Ok(())
    })();
    bytes.fill(0);
    if let Err(error) = create_result {
        let _ = unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
        let _ = directory.sync_all();
        return Err(error);
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn create_provider_effect_key_file(_path: &Path) -> Result<(), ConfigError> {
    Err(provider_effect_key_error(
        "this platform has no reviewed no-follow custody implementation",
    ))
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationConfig {
    pub peer_url: String,
    pub auth: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_addr() -> String {
    "127.0.0.1:8080".into()
}

fn default_warm_idle_ttl_secs() -> u64 {
    1800
}

fn default_adapter_idle_ttl_secs() -> u64 {
    300
}

fn default_timeout_secs() -> u64 {
    60
}

fn default_metrics_exporters() -> Vec<String> {
    vec!["prometheus".to_string()]
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsToml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_metrics_exporters")]
    pub exporters: Vec<String>,
    #[serde(default = "default_true")]
    pub turn_log: bool,
}

impl Default for MetricsToml {
    fn default() -> Self {
        Self {
            enabled: false,
            exporters: default_metrics_exporters(),
            turn_log: true,
        }
    }
}

fn default_journal_max_bytes() -> usize {
    16_777_216
}

fn default_journal_max_events() -> usize {
    100_000
}

fn default_artifact_max_bytes() -> usize {
    4_194_304
}

fn default_max_task_turns() -> usize {
    512
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TracesToml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_journal_max_bytes")]
    pub journal_max_bytes: usize,
    #[serde(default = "default_journal_max_events")]
    pub journal_max_events: usize,
    #[serde(default = "default_artifact_max_bytes")]
    pub artifact_max_bytes: usize,
    #[serde(default = "default_max_task_turns")]
    pub max_task_turns: usize,
}

impl Default for TracesToml {
    fn default() -> Self {
        Self {
            enabled: false,
            journal_max_bytes: default_journal_max_bytes(),
            journal_max_events: default_journal_max_events(),
            artifact_max_bytes: default_artifact_max_bytes(),
            max_task_turns: default_max_task_turns(),
        }
    }
}

fn default_admission_floor_gib() -> u64 {
    crate::storage_reap::DEFAULT_ADMISSION_FLOOR_GIB
}

fn default_clone_reap_lookback() -> u32 {
    crate::storage_reap_clones::DEFAULT_CLONE_REAP_LOOKBACK
}

/// `[storage]` (R2f1b custody plan §6): the D-4 admission floor and the D-2 protected roots.
///
/// Deliberately two keys. The plan removed the watermark ladder, reservations, quotas and per-repo
/// caps as W2/W4/W5 corrections — there is ONE floor, and protected roots are declared by canonical
/// identity rather than inferred from prefix, age, or size.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageToml {
    /// Refuse to START a new implement run when the data volume has less than this many GiB free.
    /// `0` disables the check — the deliberate operator opt-out, since an unmeasurable volume is
    /// otherwise refused rather than assumed empty.
    #[serde(default = "default_admission_floor_gib")]
    pub admission_floor_gib: u64,
    /// D-2 protected roots. The reapers hard-refuse anything at, inside, or containing one of these,
    /// before classification. User working checkouts, release/rollback artifacts, and the
    /// stockTrading/quant-platform repositories belong here.
    #[serde(default)]
    pub protected_roots: Vec<String>,
    /// How many commits of the source repository's main branch `storage reap --clones` searches for a
    /// clone's exact tree (the squash-landing case). A search that runs out of history answers
    /// `unknown`, which PARKS the clone — so this is a completeness knob, never a safety one.
    #[serde(default = "default_clone_reap_lookback")]
    pub clone_reap_lookback: u32,
}

impl Default for StorageToml {
    fn default() -> Self {
        Self {
            admission_floor_gib: default_admission_floor_gib(),
            protected_roots: Vec::new(),
            clone_reap_lookback: default_clone_reap_lookback(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TracesConfig {
    pub enabled: bool,
    pub journal_max_bytes: usize,
    pub journal_max_events: usize,
    pub artifact_max_bytes: usize,
    pub max_task_turns: usize,
}

/// Expand `${VAR_NAME}` placeholders in `s` using `std::env::var`.
/// Returns `Err(ConfigError::MissingEnvVar)` if any referenced variable is unset.
fn expand_env(s: &str) -> Result<String, ConfigError> {
    let mut result = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        let after_brace = &rest[start + 2..];
        let end = after_brace
            .find('}')
            .ok_or_else(|| ConfigError::MissingEnvVar("<unterminated ${...}>".into()))?;
        let var_name = &after_brace[..end];
        let value = std::env::var(var_name)
            .map_err(|_| ConfigError::MissingEnvVar(var_name.to_string()))?;
        result.push_str(&value);
        rest = &after_brace[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}

// ---------------------------------------------------------------------------
// Multi-agent registry config (Task 7 / Increment 3b).
// Parses a TOML with `[[agents]]` array + optional `[registry]` section.
// Main is rewired to use this in Task 12.
// ---------------------------------------------------------------------------

/// Top-level TOML structure for the multi-agent bridge config.
///
/// `deny_unknown_fields` (spec §6/§15.2-16): a misplaced or misspelled root
/// key — `harvest_sanitization` above all — must fail loudly instead of being
/// silently discarded. This is the spec's declared breaking config migration:
/// operators must remove, correct, or relocate unknown keys before upgrade.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryConfig {
    pub default: String,
    #[serde(default)]
    pub governance: Option<crate::governance_config::GovernanceConfigV1>,
    #[serde(default)]
    pub registry: Option<RegistrySection>,
    #[serde(default)]
    pub agents: Vec<AgentEntryToml>,
    /// Explicit ordered provider-failure fallback chains. They are admitted and
    /// frozen by policy code; phase one deliberately does not dispatch them.
    #[serde(default)]
    pub routing: RoutingToml,
    /// Exact (agent ID, dispatched model selector) billing identities. The selector
    /// is attribution.effective_model: configured model, override or fallback candidate.
    /// Adapter alias resolution never changes this key. Missing selector/match stays
    /// unmapped; no inference, probing or relabeling is performed.
    #[serde(default)]
    pub billing_identities: Vec<BillingIdentityToml>,
    /// `[[prompts]]` named-prompt registry (E8a). Each entry is `file=` XOR `text=` (+ optional
    /// `description`); workflow nodes reference one by id via `prompt = "<id>"`.
    #[serde(default)]
    pub prompts: Vec<PromptEntryToml>,
    pub server: ServerConfig,
    #[serde(default)]
    pub delegation: Option<DelegationConfig>,
    #[serde(default)]
    pub store: Option<StoreConfig>,
    #[serde(default)]
    pub security: Option<SecurityToml>,
    #[serde(default)]
    pub workflows: Vec<WorkflowToml>,
    #[serde(default)]
    pub languages: Vec<LanguageToml>,
    /// Sentinel for a top-level `[watchdog]` table: the watchdog is PER-AGENT only
    /// (`[agents.watchdog]`), so a top-level table would be silently ignored. Present →
    /// rejected in `into_snapshot` with a clear "use [agents.watchdog]" error.
    #[serde(default)]
    pub watchdog: Option<toml::Value>,
    /// Global root path that gates which per-request cwds are allowed (later tasks).
    /// Absent → no global root restriction.
    #[serde(default)]
    pub allowed_cwd_root: Option<String>,
    /// `[verify]` (Slice B2b-2): the build+test verify run after `implement` commits. Absent → skipped.
    #[serde(default)]
    pub verify: Option<VerifyToml>,
    /// `[review]` (Slice B2b-3a): the review-the-diff workflow run after `implement` commits. Absent → skipped.
    #[serde(default)]
    pub review: Option<ReviewToml>,
    /// `[implement]` (Slice B2b-3b): the review→tweak loop config. Absent → `LoopConfig::default()`.
    #[serde(default)]
    pub implement: Option<ImplementToml>,
    /// `[merge]` (ADR-0027): merge hand-off target + operator identity override. Absent → defaults.
    #[serde(default)]
    pub merge: Option<MergeToml>,
    #[serde(default)]
    pub custody: bridge_controller::custody_push::CustodyConfig,
    #[serde(default)]
    pub evidence: bridge_controller::evidence::EvidenceConfig,
    /// `[batch]` (E3): parallel batch admission limits. Absent → batch RPCs are not wired.
    #[serde(default)]
    pub batch: Option<BatchToml>,
    /// `[worktrees]` host worktree isolation. Changes require a serve restart: the spawn
    /// factory captures this config once, and hot-reload does not re-read it.
    #[serde(default)]
    pub worktrees: Option<WorktreesToml>,
    #[serde(default)]
    pub metrics: MetricsToml,
    #[serde(default)]
    pub traces: TracesToml,
    /// `[storage]` (R2f1b S3): D-4 admission floor + D-2 protected roots.
    #[serde(default)]
    pub storage: StorageToml,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchToml {
    pub max_concurrent: u32,
    #[serde(default)]
    pub default_concurrency: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchConfig {
    pub max_concurrent: u32,
    pub default_concurrency: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricsConfig {
    pub enabled: bool,
    pub prometheus: bool,
    pub turn_log: bool,
}

/// Host worktree isolation config. Changes require a serve restart because the spawn
/// factory captures `[worktrees]` once at startup; hot-reload does not re-read it.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreesToml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub root: Option<String>,
}

/// Reject a worktrees root inside a git repo (a worktree there dirties the source) OR inside
/// allowed_cwd_root (the gate root must stay clean). Walks to the nearest existing ancestor for the
/// git probe; canonicalizes (nearest-existing-ancestor lenient) for the allowed-root containment.
pub fn preflight_worktrees_root(
    root: &Path,
    allowed_cwd_root: Option<&bridge_core::SessionCwd>,
) -> Result<(), ConfigError> {
    let probe = nearest_existing_ancestor(root)?;
    // This preflight also runs from the strictly read-only `storage report` path (via
    // `worktree_runtime_parts`), against a directory the bridge does not control. It therefore uses the
    // SAME hardened invocation set as `storage_report::git_ro`: no index rewrites, no repo-configured
    // program execution, no network, no credential prompt.
    let out = std::process::Command::new("git")
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .arg("-C")
        .arg(&probe)
        .args(["rev-parse", "--is-inside-work-tree"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output();
    if matches!(out, Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
    {
        return Err(ConfigError::Registry(format!(
            "[worktrees] root {root:?} is inside a git repo; choose a root outside any repo"
        )));
    }

    if let Some(allowed) = allowed_cwd_root {
        let root_canon = canonicalize_lenient_session_cwd(root)?;
        let allowed_canon = canonicalize_lenient_session_cwd(Path::new(allowed.as_str()))?;
        if root_canon.is_under(&allowed_canon) {
            return Err(ConfigError::Registry(
                "[worktrees] root must be outside allowed_cwd_root".into(),
            ));
        }
    }

    Ok(())
}

fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf, ConfigError> {
    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent().ok_or_else(|| {
            ConfigError::Registry(format!(
                "[worktrees] root {path:?} has no existing ancestor"
            ))
        })?;
    }
    Ok(probe.to_path_buf())
}

fn canonicalize_lenient_session_cwd(path: &Path) -> Result<bridge_core::SessionCwd, ConfigError> {
    let mut existing = path;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let canonical = loop {
        match std::fs::canonicalize(existing) {
            Ok(c) => break c,
            Err(_) => {
                let file = existing.file_name().ok_or_else(|| {
                    ConfigError::Registry(format!(
                        "[worktrees] path {path:?} has no canonical root"
                    ))
                })?;
                tail.push(file.to_os_string());
                existing = existing.parent().ok_or_else(|| {
                    ConfigError::Registry(format!(
                        "[worktrees] path {path:?} has no canonical root"
                    ))
                })?;
            }
        }
    };
    let mut out = canonical;
    for seg in tail.iter().rev() {
        out.push(seg);
    }
    bridge_core::SessionCwd::parse(&out.to_string_lossy())
        .map_err(|e| ConfigError::Registry(format!("[worktrees] canonical path {out:?}: {e:?}")))
}

/// `deny_unknown_fields` (spec §6/§15.2-16): `harvest_sanitization` is a NODE
/// key; placed on `[[workflows]]` it must be a hard parse error, not silently
/// ignored. Same breaking-migration stance as `RegistryConfig`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowToml {
    pub id: String,
    /// Preserve revisions for local `run-workflow` reviews. Implement review steps are always reviews.
    #[serde(default)]
    pub review: bool,
    #[serde(default)]
    pub task_class: Option<String>,
    #[serde(default)]
    pub liveness_profile: Option<String>,
    #[serde(default)]
    pub fan_out_policy: Option<String>,
    #[serde(default)]
    pub fixed_grace_ms: Option<u64>,
    #[serde(default)]
    pub synthesis_mode: Option<String>,
    #[serde(default)]
    pub max_work_cutoff_ms: Option<u64>,
    #[serde(default)]
    pub max_reason: Option<String>,
    /// `silence_cutoff = "off" | <secs>`: the silence cutoff of this workflow's node turns.
    /// Absent inherits each node agent's `[agents.liveness]`, else 30 minutes.
    #[serde(default)]
    pub silence_cutoff: Option<LivenessSettingToml>,
    #[serde(default)]
    pub panel: Option<PanelTomlSection>,
    #[serde(default)]
    pub nodes: Vec<WorkflowNodeToml>,
}

/// A liveness duration written as the string `"off"` or as whole seconds. Seconds go through the
/// shared [`bridge_core::turn_liveness::parse_liveness_secs_v1`], so `0` is off as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessSettingToml {
    Off,
    Secs(u64),
}

impl<'de> serde::Deserialize<'de> for LivenessSettingToml {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = LivenessSettingToml;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("\"off\" or whole seconds")
            }

            fn visit_u64<E: serde::de::Error>(self, secs: u64) -> Result<Self::Value, E> {
                Ok(LivenessSettingToml::Secs(secs))
            }

            fn visit_i64<E: serde::de::Error>(self, secs: i64) -> Result<Self::Value, E> {
                u64::try_from(secs)
                    .map(LivenessSettingToml::Secs)
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(secs), &self))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == "off" {
                    Ok(LivenessSettingToml::Off)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl LivenessSettingToml {
    fn to_override(
        self,
    ) -> Result<
        bridge_core::turn_liveness::LivenessOverrideV1,
        bridge_core::turn_liveness::LivenessDurationError,
    > {
        match self {
            Self::Off => Ok(bridge_core::turn_liveness::LivenessOverrideV1::Off),
            Self::Secs(secs) => bridge_core::turn_liveness::parse_liveness_secs_v1(secs),
        }
    }
}

impl WorkflowToml {
    fn execution_controls(
        &self,
    ) -> Result<Option<bridge_core::execution_policy::WorkflowControlDefaultsV1>, ConfigError> {
        use bridge_core::execution_policy::{
            FanOutPolicyV1, LivenessProfileIdV1, SynthesisModeV1, TaskClassV1,
            WorkflowControlDefaultsV1,
        };

        let omitted = self.task_class.is_none()
            && self.liveness_profile.is_none()
            && self.fan_out_policy.is_none()
            && self.fixed_grace_ms.is_none()
            && self.synthesis_mode.is_none()
            && self.max_work_cutoff_ms.is_none()
            && self.max_reason.is_none()
            && self.silence_cutoff.is_none();
        if omitted {
            return Ok(None);
        }

        let invalid = |field: &str, value: &str| {
            ConfigError::Registry(format!(
                "workflow {} has invalid {field} value {value:?}",
                self.id
            ))
        };
        let task_class = self
            .task_class
            .as_deref()
            .map(|value| match value {
                "other" => Ok(TaskClassV1::Other),
                "review_high_xhigh" => Ok(TaskClassV1::ReviewHighXhigh),
                _ => Err(invalid("task_class", value)),
            })
            .transpose()?;
        let liveness_profile = self
            .liveness_profile
            .as_deref()
            .map(|value| match value {
                "legacy_bounded_v1" => Ok(LivenessProfileIdV1::LegacyBoundedV1),
                "review_high_xhigh_v1" => Ok(LivenessProfileIdV1::ReviewHighXhighV1),
                _ => Err(invalid("liveness_profile", value)),
            })
            .transpose()?;
        let fan_out = match (self.fan_out_policy.as_deref(), self.fixed_grace_ms) {
            (None, None) => None,
            (None, Some(_)) => {
                return Err(ConfigError::Registry(format!(
                    "workflow {} fixed_grace_ms requires fan_out_policy=\"fixed_grace\"",
                    self.id
                )))
            }
            (Some("bounded_independent"), None) => Some(FanOutPolicyV1::BoundedIndependent),
            (Some("fail_fast"), None) => Some(FanOutPolicyV1::FailFast),
            (Some("fixed_grace"), Some(grace_ms)) if grace_ms > 0 => {
                Some(FanOutPolicyV1::FixedGrace { grace_ms })
            }
            (Some("fixed_grace"), _) => {
                return Err(ConfigError::Registry(format!(
                    "workflow {} fixed_grace requires a positive fixed_grace_ms",
                    self.id
                )))
            }
            (Some(value @ ("bounded_independent" | "fail_fast")), Some(_)) => {
                return Err(ConfigError::Registry(format!(
                    "workflow {} fan_out_policy={value:?} forbids fixed_grace_ms",
                    self.id
                )))
            }
            (Some(value), _) => return Err(invalid("fan_out_policy", value)),
        };
        let synthesis = self
            .synthesis_mode
            .as_deref()
            .map(|value| match value {
                "strict" => Ok(SynthesisModeV1::Strict),
                "degraded" => Ok(SynthesisModeV1::Degraded),
                _ => Err(invalid("synthesis_mode", value)),
            })
            .transpose()?;
        if self.max_work_cutoff_ms.is_some() != self.max_reason.is_some() {
            return Err(ConfigError::Registry(format!(
                "workflow {} max_work_cutoff_ms and max_reason must be supplied together",
                self.id
            )));
        }
        let silence_cutoff = self
            .silence_cutoff
            .map(LivenessSettingToml::to_override)
            .transpose()
            .map_err(|error| {
                ConfigError::Registry(format!(
                    "workflow {} has invalid silence_cutoff: {error}",
                    self.id
                ))
            })?;

        Ok(Some(WorkflowControlDefaultsV1 {
            task_class,
            liveness_profile,
            fan_out,
            synthesis,
            max_work_cutoff_ms: self.max_work_cutoff_ms,
            max_reason: self.max_reason.clone(),
            silence_cutoff,
        }))
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanelTomlSection {
    #[serde(default)]
    pub weights: BTreeMap<String, f64>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryToml {
    pub max_attempts: u32,
    pub backoff_ms: u64,
    #[serde(default)]
    pub backoff_cap_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowNodeToml {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<bridge_core::domain::Effort>,
    #[serde(default)]
    pub mode: Option<String>,
    pub id: String,
    pub agent: String,
    #[serde(default)]
    pub prompt_file: Option<String>,
    /// Inline text escape hatch. Prefer a named `[[prompts]]` registry entry for reusable prompts.
    #[serde(default)]
    pub prompt_text: Option<String>,
    /// E8a: reference a `[[prompts]]` entry by id (alternative to file/text; exactly one per node).
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub retry: Option<RetryToml>,
    #[serde(default)]
    pub harvest_sanitization: Option<HarvestSanitizationMode>,
}

/// `[[prompts]]` registry entry (E8a). Exactly one of `file` / `text` is required (validated at load).
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptEntryToml {
    pub id: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PromptSource {
    File {
        #[allow(dead_code)]
        relative: String,
        #[allow(dead_code)]
        absolute: std::path::PathBuf,
    },
    Text,
}

#[derive(Debug, Clone)]
pub struct ResolvedPrompt {
    pub template: String,
    // `description`/`source` are unread in E8a (RR-FIX-3: `prompt list` reads `cfg.prompts` directly; the
    // seam + `show` read only `.template`). E8b (composition / `prompt show --resolved`) reads them.
    #[allow(dead_code)]
    pub description: Option<String>,
    #[allow(dead_code)]
    pub source: PromptSource,
}

/// Resolve ONE `[[prompts]]` entry: validate the id, require exactly-one-of `file`/`text`, read the file.
/// Empty template permitted (matches an empty `prompt_file` today). `base` = the config file's directory.
/// `pub(crate)` so the `prompt show` CLI can resolve a single entry.
pub(crate) fn resolve_one(
    entry: &PromptEntryToml,
    base: &std::path::Path,
) -> Result<ResolvedPrompt, ConfigError> {
    bridge_core::ids::PromptId::parse(entry.id.clone())
        .map_err(|_| ConfigError::Registry(format!("prompt id {:?} is invalid", entry.id)))?;
    match (&entry.file, &entry.text) {
        (Some(f), None) => {
            let path = base.join(f);
            let template = std::fs::read_to_string(&path).map_err(|e| {
                ConfigError::Registry(format!("prompt {:?} file {:?}: {e}", entry.id, path))
            })?;
            Ok(ResolvedPrompt {
                template,
                description: entry.description.clone(),
                source: PromptSource::File {
                    relative: f.clone(),
                    absolute: path,
                },
            })
        }
        (None, Some(t)) => Ok(ResolvedPrompt {
            template: t.clone(),
            description: entry.description.clone(),
            source: PromptSource::Text,
        }),
        _ => Err(ConfigError::Registry(format!(
            "prompt {:?} must set exactly one of `file` or `text`",
            entry.id
        ))),
    }
}

/// Eagerly resolve ALL registered prompts (fail-fast at boot); duplicate ids rejected. Used by the load
/// seam (NOT by `prompt list`, which is lazy/no-I/O).
pub(crate) fn resolve_prompt_registry(
    prompts: &[PromptEntryToml],
    base: &std::path::Path,
) -> Result<std::collections::BTreeMap<bridge_core::ids::PromptId, ResolvedPrompt>, ConfigError> {
    use bridge_core::ids::PromptId;
    let mut map = std::collections::BTreeMap::new();
    for entry in prompts {
        let id = PromptId::parse(entry.id.clone())
            .map_err(|_| ConfigError::Registry(format!("prompt id {:?} is invalid", entry.id)))?;
        let resolved = resolve_one(entry, base)?;
        if map.insert(id, resolved).is_some() {
            return Err(ConfigError::Registry(format!(
                "duplicate prompt id {:?}",
                entry.id
            )));
        }
    }
    Ok(map)
}

/// Deserialize ONLY the `[[prompts]]` array, tolerant of (ignoring) every other section. This powers
/// `prompt list/show` so they work even when the agent/workflow config has unrelated errors (no
/// agent/DAG/snapshot validation runs). E8a.
pub(crate) fn parse_prompts_only(toml_str: &str) -> Result<Vec<PromptEntryToml>, ConfigError> {
    #[derive(serde::Deserialize)]
    struct PromptsOnly {
        #[serde(default)]
        prompts: Vec<PromptEntryToml>,
    }
    let parsed: PromptsOnly = toml::from_str(toml_str)
        .map_err(|e| ConfigError::Registry(format!("config parse: {e}")))?;
    Ok(parsed.prompts)
}

/// `[registry]` section — optional; controls which cmds are allowed.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySection {
    #[serde(default)]
    pub allowed_cmds: Vec<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingToml {
    #[serde(default)]
    pub chains: Vec<FallbackChainToml>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingCandidateToml {
    pub agent: String,
    pub model: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackChainToml {
    pub id: String,
    pub source: RoutingCandidateToml,
    pub causes: Vec<bridge_core::routing::FallbackCauseV1>,
    pub steps: Vec<RoutingCandidateToml>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingIdentityToml {
    pub agent: String,
    pub model: String,
    pub account_group: String,
    #[allow(dead_code)]
    pub billing_mode: bridge_core::routing::BillingModeV1,
}

/// One entry in the `[[agents]]` array, as parsed from TOML.
/// String fields are converted to typed domain values in `into_snapshot`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEntryToml {
    pub id: String,
    /// Required for `kind="acp"`; absent for non-process kinds (e.g. `Api`).
    #[serde(default)]
    pub cmd: Option<String>,
    /// OpenAI-compatible base URL; required for `kind="api"`.
    #[serde(default)]
    pub base_url: Option<String>,
    /// NAME of an env var holding a bearer token for `kind="api"` (never the secret).
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Parsed to `AgentKind` in `into_snapshot`; "acp" (default).
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Parsed to `Effort` in `into_snapshot`; valid values: minimal/low/medium/high/xhigh/max.
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    /// Enable a fixed `PONG` smoke before the first real workflow turn for this agent.
    #[serde(default)]
    pub preflight: bool,
    /// Ordered raw model ids tried when the preflight smoke fails.
    #[serde(default)]
    pub fallback_models: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Static ACP session cwd for this agent (distinct from any host process cwd).
    /// When absent falls back to `cwd` then `"."` at mint time.
    #[serde(default)]
    pub session_cwd: Option<String>,
    /// The enforced `[sandbox]` block (B1). Converted to `SandboxConfig` + S0/S2-checked in `into_snapshot`.
    #[serde(default)]
    pub sandbox: Option<SandboxToml>,
    /// Optional per-agent E9 watchdog. Absent means disabled.
    #[serde(default)]
    pub watchdog: Option<WatchdogToml>,
    /// Optional per-agent turn liveness defaults. Absent keeps the built-in silence and work
    /// cutoffs.
    #[serde(default)]
    pub liveness: Option<AgentLivenessToml>,
    #[serde(default)]
    pub auth_method: Option<String>,
    /// Credentials are supplied out of band (for example by a mounted auth file),
    /// so the bridge must not invoke an interactive ACP auth method.
    #[serde(default)]
    pub pre_authenticated: bool,
    /// Target capability for the local R2d fallback planner. This does not assert content trust or
    /// authorize execution; absent/default false keeps existing entries ineligible.
    #[serde(default)]
    pub host_fallback_eligible: bool,
    /// Send `/rename <name>` to each agent session this entry mints, so `codex-acp` finds an
    /// explicit name after the first turn and skips its title-generation thread. Absent/default
    /// false; only valid when `cmd` is `codex-acp`.
    #[serde(default)]
    pub rename_new_sessions: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub version: Option<String>,
    /// `[[agents.mcp]]` — MCP servers to offer this agent (ADR-0028). Converted + validated in `into_snapshot`.
    #[serde(default)]
    pub mcp: Vec<McpToml>,
    /// Config-equivalent prompt trust; prefer operator-controlled sources outside untrusted checkouts.
    #[serde(default, deserialize_with = "skills::deserialize_declarations")]
    pub skills: Vec<skills::SkillDeclaration>,
    /// Override the auto-detected MCP delivery channel: `acp` | `codex_native` | `kiro_native`.
    #[serde(default)]
    pub mcp_delivery: Option<String>,
    #[serde(default)]
    pub extensions: BTreeMap<String, toml::Value>,
}

/// `[[agents.mcp]]` — one MCP server offered to an agent. `args`/`env` values may contain `{cwd}`
/// (the session repo); `command` must be a literal path (no `{...}`).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpToml {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvToml>,
}

/// `[[agents.mcp.env]]` — a name/value env pair for an MCP server (value may contain `{cwd}`).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvToml {
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub value_from_env: Option<String>,
}

/// Convert + validate `[[agents.mcp]]` into domain `McpServerSpec`s: non-empty/unique names, a
/// brace-free `command`, and `{cwd}`-only templating in args/env values (ADR-0028).
/// A TOML bare key (`A-Za-z0-9_-`, non-empty) — usable unquoted in a dotted `-c mcp_servers.<k>.*`
/// path. MCP server + env names must satisfy this so the codex `-c` override paths are well-formed.
fn is_toml_bare_key(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_environment_reference(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(first) if first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_direct_bridge_mcp_loopback(command: &str, args: &[String]) -> bool {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let is_bridge = {
        let name = base;
        name.eq_ignore_ascii_case("a2a-bridge") || name.eq_ignore_ascii_case("a2a-bridge.exe")
    };
    is_bridge && args.first().map(String::as_str) == Some("mcp")
}

fn build_mcp_specs(
    mcp: &[McpToml],
    agent_id: &str,
) -> Result<Vec<bridge_core::mcp::McpServerSpec>, ConfigError> {
    use bridge_core::mcp::{validate_cwd_template, McpServerSpec};
    let err = |m: String| ConfigError::Registry(format!("agent {agent_id:?}: {m}"));
    let mut names = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(mcp.len());
    for m in mcp {
        if m.name.trim().is_empty() {
            return Err(err("mcp.name must be non-empty".into()));
        }
        if !is_toml_bare_key(&m.name) {
            return Err(err(format!(
                "mcp name {:?} must be a bare key (A-Za-z0-9_-) — it forms a `mcp_servers.<name>` config path",
                m.name
            )));
        }
        if !names.insert(m.name.clone()) {
            return Err(err(format!("duplicate mcp name {:?}", m.name)));
        }
        if m.command.trim().is_empty() {
            return Err(err(format!("mcp {:?}: command must be non-empty", m.name)));
        }
        if m.command.contains('{') || m.command.contains('}') {
            return Err(err(format!(
                "mcp {:?}: command must be a literal path (no `{{...}}`)",
                m.name
            )));
        }
        if is_direct_bridge_mcp_loopback(&m.command, &m.args) {
            return Err(err(format!(
                "mcp {:?}: managed-agent loopback to `a2a-bridge mcp` is unsupported; invoke the bridge MCP from an external controller",
                m.name
            )));
        }
        for a in &m.args {
            validate_cwd_template(a).map_err(|e| err(format!("mcp {:?} arg: {e}", m.name)))?;
        }
        let mut env_names = std::collections::HashSet::new();
        let mut env = Vec::with_capacity(m.env.len());
        for e in &m.env {
            if e.name.trim().is_empty() {
                return Err(err(format!("mcp {:?}: env name must be non-empty", m.name)));
            }
            if !is_toml_bare_key(&e.name) {
                return Err(err(format!(
                    "mcp {:?}: env name {:?} must be a bare key (A-Za-z0-9_-)",
                    m.name, e.name
                )));
            }
            if e.name
                .eq_ignore_ascii_case(bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV)
            {
                return Err(err(format!(
                    "mcp {:?}: env name {:?} is reserved for bridge-managed MCP lineage",
                    m.name, e.name
                )));
            }
            if !env_names.insert(e.name.clone()) {
                return Err(err(format!(
                    "mcp {:?}: duplicate env name {:?}",
                    m.name, e.name
                )));
            }
            let source = match (&e.value, &e.value_from_env) {
                (Some(value), None) => {
                    validate_cwd_template(value).map_err(|x| {
                        err(format!("mcp {:?} env {:?}: {x}", m.name, e.name))
                    })?;
                    bridge_core::mcp::McpEnvValueSourceV1::PublicLiteral(value.clone())
                }
                (None, Some(variable)) if is_environment_reference(variable) => {
                    let value = std::env::var(variable).map_err(|_| {
                        err(format!(
                            "mcp {:?} env {:?}: referenced environment variable is missing or non-Unicode",
                            m.name, e.name
                        ))
                    })?;
                    let resolved = bridge_core::mcp::SecretString::new(value).map_err(|message| {
                        err(format!("mcp {:?} env {:?}: {message}", m.name, e.name))
                    })?;
                    bridge_core::mcp::McpEnvValueSourceV1::SecretFromEnv {
                        variable: variable.clone(),
                        resolved,
                    }
                }
                (None, Some(_)) => {
                    return Err(err(format!(
                        "mcp {:?} env {:?}: value_from_env must be a non-empty environment variable name",
                        m.name, e.name
                    )))
                }
                (Some(_), Some(_)) => {
                    return Err(err(format!(
                        "mcp {:?} env {:?}: set exactly one of value or value_from_env",
                        m.name, e.name
                    )))
                }
                (None, None) => {
                    return Err(err(format!(
                        "mcp {:?} env {:?}: set exactly one of value or value_from_env",
                        m.name, e.name
                    )))
                }
            };
            env.push((e.name.clone(), source));
        }
        out.push(McpServerSpec {
            name: m.name.clone(),
            command: m.command.clone(),
            args: m.args.clone(),
            env,
        });
    }
    Ok(out)
}

/// The file name of an agent's `cmd`, which is how the adapter behind an entry is told apart
/// whether `cmd` is a bare program name or a full path.
fn cmd_file_name(cmd: Option<&str>) -> Option<&str> {
    cmd.and_then(|c| std::path::Path::new(c).file_name())
        .and_then(|s| s.to_str())
}

/// Whether `cmd` launches the codex adapter under its own file name. A wrapper script with
/// another name is not recognized, on a host and in a container alike.
fn cmd_is_codex_acp(cmd: Option<&str>) -> bool {
    cmd_file_name(cmd) == Some("codex-acp")
}

/// Resolve the MCP delivery channel: explicit `mcp_delivery` override wins; else auto-detect from the
/// `cmd` basename. Only required when the agent actually has MCP servers (`has_mcp`).
fn resolve_mcp_delivery(
    explicit: Option<&str>,
    cmd: Option<&str>,
    has_mcp: bool,
    agent_id: &str,
) -> Result<bridge_core::mcp::McpDelivery, ConfigError> {
    use bridge_core::mcp::McpDelivery;
    if let Some(s) = explicit {
        return match s {
            "acp" => Ok(McpDelivery::Acp),
            "codex_native" => Ok(McpDelivery::CodexNative),
            "kiro_native" => Ok(McpDelivery::KiroNative),
            other => Err(ConfigError::Registry(format!(
                "agent {agent_id:?}: invalid mcp_delivery {other:?} (acp|codex_native|kiro_native)"
            ))),
        };
    }
    match cmd_file_name(cmd) {
        Some("claude-agent-acp") => Ok(McpDelivery::Acp),
        Some("codex-acp") => Ok(McpDelivery::CodexNative),
        Some("kiro-cli") => Ok(McpDelivery::KiroNative),
        _ if has_mcp => Err(ConfigError::Registry(format!(
            "agent {agent_id:?}: cannot auto-detect mcp_delivery from cmd {cmd:?}; set mcp_delivery explicitly"
        ))),
        _ => Ok(McpDelivery::Acp),
    }
}

/// `[agents.sandbox]` TOML mirror. Flat for ergonomics; converted to the typed (data-carrying)
/// `EgressPolicy` in `into_snapshot` (which rejects `locked` without `network`+`proxy`).
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxToml {
    #[serde(default)]
    pub runtime: Option<String>,
    pub image: String,
    pub mount: String,
    pub access: String, // "ro" | "rw"
    pub egress: String, // "locked" | "open"
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
}

/// `[agents.watchdog]` TOML mirror. Durations are positive seconds and are converted to
/// [`bridge_core::domain::WatchdogConfig`] in `into_snapshot`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchdogToml {
    pub idle_timeout_secs: u64,
    pub hard_wall_clock_secs: u64,
}

/// `[agents.liveness]` TOML mirror. Whole seconds, `0` = off, at most 30 days; converted to
/// [`bridge_core::domain::AgentLivenessConfig`] in `into_snapshot` through the shared
/// [`bridge_core::turn_liveness::parse_liveness_secs_v1`].
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentLivenessToml {
    #[serde(default)]
    pub silence_cutoff_secs: Option<u64>,
    #[serde(default)]
    pub work_cutoff_secs: Option<u64>,
}

impl AgentLivenessToml {
    /// `Ok(None)` when the table sets neither field, so an empty table changes nothing.
    fn to_config(
        &self,
        agent: &str,
    ) -> Result<Option<bridge_core::domain::AgentLivenessConfig>, ConfigError> {
        let parse = |field: &str, secs: Option<u64>| {
            secs.map(bridge_core::turn_liveness::parse_liveness_secs_v1)
                .transpose()
                .map_err(|error| {
                    ConfigError::Registry(format!("agent {agent:?}: liveness {field}: {error}"))
                })
        };
        let config = bridge_core::domain::AgentLivenessConfig {
            silence_cutoff: parse("silence_cutoff_secs", self.silence_cutoff_secs)?,
            work_cutoff: parse("work_cutoff_secs", self.work_cutoff_secs)?,
        };
        Ok((config != bridge_core::domain::AgentLivenessConfig::default()).then_some(config))
    }
}

fn default_gate() -> bool {
    true
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanguageVerifyToml {
    pub name: String,
    pub cmd: String,
    #[serde(default = "default_gate")]
    pub gate: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanguageToml {
    pub id: String,
    pub fetch: String,
    pub fetch_env: Option<std::collections::BTreeMap<String, String>>,
    pub warm_cache: String,
    pub dep_cache_path: String,
    pub verify_cache_path: String,
    pub lsp_env: Option<std::collections::BTreeMap<String, String>>,
    pub writer_env: Option<std::collections::BTreeMap<String, String>>,
    pub verify_env: Option<std::collections::BTreeMap<String, String>>,
    pub image: Option<String>,
    #[serde(default)]
    pub verify: Vec<LanguageVerifyToml>,
}

/// `[verify]` (Slice B2b-2): the build+test verify the `implement` subcommand runs after the commit.
/// Egress reuses the shared `parse_egress_fields` invariant (locked ⇒ network+proxy).
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyToml {
    #[serde(default)]
    pub runtime: Option<String>,
    pub image: String,
    pub cache: String,
    pub egress: String,
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
    /// REMOVED — moved to `[[languages.verify]]`. Kept ONLY to reject legacy configs loudly:
    /// even with deny_unknown_fields, an explicit field gives a clearer rejection than the
    /// generic unknown-field message. `Option<toml::Value>` detects PRESENCE without reading any fields.
    pub commands: Option<toml::Value>,
}

impl VerifyToml {
    pub fn to_config(&self) -> Result<VerifyConfig, ConfigError> {
        let egress = parse_egress_fields(&self.egress, &self.network, &self.proxy, &self.no_proxy)?;
        Ok(VerifyConfig {
            runtime: self.runtime.clone(),
            image: self.image.clone(),
            cache: self.cache.clone(),
            egress,
        })
    }
}

/// Gate the resolved `[verify]` runtime against the snapshot's allowlist. PURE — call it once after
/// `into_snapshot()` at each `implement` site with `&snapshot.allowed_cmds`. Only an `Ok` config is
/// checked; a prior `Err` (e.g. empty commands) and `None` pass through untouched (so `None` stays
/// `VerifyOutcome::NotConfigured`, never becomes `ConfigError`). The `"docker"` default is applied HERE
/// to mirror [`bridge_core::domain::SandboxConfig::runtime`] — a defaulted `[verify].runtime` otherwise
/// only resolves to `"docker"` later in `compose_sandbox`, so the gate must apply the same default to
/// check the value that will actually run. A disallowed runtime becomes `ConfigError`, which flows into
/// the existing `VerifyOutcome::ConfigError` path (no container spawns).
pub fn gate_verify_runtime(
    verify_cfg: Option<Result<VerifyConfig, ConfigError>>,
    allowed_cmds: &[String],
) -> Option<Result<VerifyConfig, ConfigError>> {
    match verify_cfg {
        Some(Ok(mut vc)) => {
            // Resolve the default from the SINGLE source so the gate and `compose_sandbox` can't disagree.
            let rt = vc
                .runtime
                .as_deref()
                .unwrap_or(bridge_core::domain::DEFAULT_RUNTIME)
                .to_string();
            if allowed_cmds.contains(&rt) {
                // NORMALIZE: make the resolved runtime explicit so no downstream consumer re-defaults
                // (the verify runner + the preflight read this exact value).
                vc.runtime = Some(rt);
                Some(Ok(vc))
            } else {
                Some(Err(ConfigError::Registry(format!(
                    "verify runtime not allowed: {rt:?} — add it to [registry].allowed_cmds or set [verify].runtime"
                ))))
            }
        }
        other => other,
    }
}

fn default_review_workflow() -> String {
    "implement-review".to_string()
}

fn default_slice_cmd() -> String {
    "~/code/slicing/target/release/prism".to_string()
}

fn default_slice_timeout_secs() -> u64 {
    60
}

fn default_slice_max_bytes() -> usize {
    200_000
}

fn default_light_max_lines() -> usize {
    15
}

fn default_light_max_files() -> usize {
    2
}

fn default_thorough_min_lines() -> usize {
    150
}

fn default_thorough_min_files() -> usize {
    6
}

fn default_depth_str() -> String {
    "auto".to_string()
}

/// `[review]` (Slice B2b-3a): the review-the-diff workflow run after `implement` commits + verifies.
/// Only NAMES a workflow id (model is an agent-level property); absent → review skipped.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewToml {
    #[serde(default = "default_review_workflow")]
    pub workflow: String,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_slice_cmd")]
    pub slice_cmd: String,
    #[serde(default = "default_slice_timeout_secs")]
    pub slice_timeout_secs: u64,
    #[serde(default = "default_slice_max_bytes")]
    pub slice_max_bytes: usize,
    #[serde(default = "default_light_max_lines")]
    pub light_max_lines: usize,
    #[serde(default = "default_light_max_files")]
    pub light_max_files: usize,
    #[serde(default = "default_thorough_min_lines")]
    pub thorough_min_lines: usize,
    #[serde(default = "default_thorough_min_files")]
    pub thorough_min_files: usize,
    #[serde(default = "default_depth_str")]
    pub default_depth: String,
}

/// Parsed `[review]`: the workflow id is parsed (validated) HERE, pre-commit, so the post-commit lookup is
/// infallible (a malformed id surfaces as a soft `ConfigError`, never an abort after the commit).
#[derive(Debug, Clone)]
pub struct ReviewConfig {
    pub workflow: bridge_core::ids::WorkflowId,
    pub max_output_bytes: usize,
    pub timeout: std::time::Duration,
    pub slice_cmd: std::path::PathBuf,
    pub slice_timeout: std::time::Duration,
    pub slice_max_bytes: usize,
    pub light_max_lines: usize,
    pub light_max_files: usize,
    pub thorough_min_lines: usize,
    pub thorough_min_files: usize,
    pub default_depth: crate::review::Depth,
}

fn shellexpand_tilde(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => p.to_string(),
        },
        None => p.to_string(),
    }
}

impl ReviewToml {
    pub fn to_config(&self) -> Result<ReviewConfig, ConfigError> {
        let workflow = bridge_core::ids::WorkflowId::parse(self.workflow.clone())
            .map_err(|e| ConfigError::Registry(format!("[review] workflow id: {e:?}")))?;
        let max_output_bytes = self
            .max_output_bytes
            .filter(|&n| n > 0)
            .unwrap_or(16 * 1024);
        let timeout = std::time::Duration::from_secs(self.timeout_secs.unwrap_or(300));
        if self.light_max_lines == 0 || self.light_max_files == 0 {
            return Err(ConfigError::Registry(
                "[review] light_max_lines/light_max_files must be > 0".into(),
            ));
        }
        if self.thorough_min_lines <= self.light_max_lines
            || self.thorough_min_files <= self.light_max_files
        {
            return Err(ConfigError::Registry(
                "[review] thorough_min_lines/thorough_min_files must be > light_max_lines/light_max_files".into(),
            ));
        }
        let default_depth = crate::review::Depth::parse_flag(&self.default_depth)
            .map_err(|e| ConfigError::Registry(format!("[review] default_depth: {e}")))?;
        if self.slice_timeout_secs == 0 || self.slice_max_bytes == 0 {
            return Err(ConfigError::Registry(
                "[review] slice_timeout_secs/slice_max_bytes must be > 0".into(),
            ));
        }
        let slice_cmd = std::path::PathBuf::from(shellexpand_tilde(&self.slice_cmd));
        Ok(ReviewConfig {
            workflow,
            max_output_bytes,
            timeout,
            slice_cmd,
            slice_timeout: std::time::Duration::from_secs(self.slice_timeout_secs),
            slice_max_bytes: self.slice_max_bytes,
            light_max_lines: self.light_max_lines,
            light_max_files: self.light_max_files,
            thorough_min_lines: self.thorough_min_lines,
            thorough_min_files: self.thorough_min_files,
            default_depth,
        })
    }
}

/// `[implement]` (Slice B2b-3b): bounds + names the fix workflow for the review→tweak loop.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImplementToml {
    #[serde(default)]
    pub clone_config_guard: Option<bool>,
    #[serde(default)]
    pub clone_config_extra_keys: Vec<String>,
    #[serde(default)]
    pub max_attempts: Option<u32>,
    #[serde(default)]
    pub fix_workflow: Option<String>,
    #[serde(default)]
    pub max_session_respawns: Option<u32>,
}

/// Parsed `[implement]`: a validated max + a parsed fix-workflow id (so the post-commit lookup is a soft
/// `FixUnavailable`, never an abort). A malformed block is fail-loud PRE-clone (resolved before the clone).
#[derive(Debug, Clone)]
pub struct LoopConfig {
    pub clone_config: bridge_controller::clone_config::CloneConfigPolicy,
    pub max_attempts: u32,
    pub fix_workflow: bridge_core::ids::WorkflowId,
    pub max_session_respawns: u32,
}

fn default_fix_workflow_id() -> bridge_core::ids::WorkflowId {
    bridge_core::ids::WorkflowId::parse("implement-fix").expect("static id is valid")
}

const IMPLEMENT_HARD_MAX: u32 = 10;
pub const RESPAWN_HARD_MAX: u32 = 20;

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            clone_config: Default::default(),
            max_attempts: 3,
            fix_workflow: default_fix_workflow_id(),
            max_session_respawns: 3,
        }
    }
}

impl ImplementToml {
    fn clone_config_policy(
        &self,
    ) -> Result<bridge_controller::clone_config::CloneConfigPolicy, ConfigError> {
        let policy = bridge_controller::clone_config::CloneConfigPolicy {
            enabled: self.clone_config_guard.unwrap_or(true),
            extra_keys: self.clone_config_extra_keys.clone(),
        };
        policy.validate().map_err(ConfigError::Registry)?;
        Ok(policy)
    }

    pub fn to_config(&self) -> Result<LoopConfig, ConfigError> {
        let max_attempts = match self.max_attempts {
            None => 3,
            Some(0) => {
                return Err(ConfigError::Registry(
                    "[implement] max_attempts must be >= 1".into(),
                ));
            }
            Some(n) if n > IMPLEMENT_HARD_MAX => {
                eprintln!(
                    "[implement] max_attempts {n} > {IMPLEMENT_HARD_MAX}; clamping to {IMPLEMENT_HARD_MAX}"
                );
                IMPLEMENT_HARD_MAX
            }
            Some(n) => n,
        };
        let fix_workflow = match &self.fix_workflow {
            Some(s) => bridge_core::ids::WorkflowId::parse(s.clone()).map_err(|e| {
                ConfigError::Registry(format!("[implement] fix_workflow id: {e:?}"))
            })?,
            None => default_fix_workflow_id(),
        };
        let max_session_respawns = match self.max_session_respawns {
            None => 3,
            Some(0) => 0, // explicit opt-out: disables in-process warm-session respawns.
            Some(n) if n > RESPAWN_HARD_MAX => {
                eprintln!(
                    "[implement] max_session_respawns {n} > {RESPAWN_HARD_MAX}; clamping to {RESPAWN_HARD_MAX}"
                );
                RESPAWN_HARD_MAX
            }
            Some(n) => n,
        };
        let clone_config = self.clone_config_policy()?;
        Ok(LoopConfig {
            clone_config,
            max_attempts,
            fix_workflow,
            max_session_respawns,
        })
    }
}

/// `[merge]` (ADR-0027) raw TOML: target branch + optional operator identity override. No env expansion
/// (merge takes literal strings); unknown keys inside `[merge]` are rejected so misplaced
/// bridge-wide controls fail loudly instead of being silently ignored.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeToml {
    pub target_ref: Option<String>,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
}

impl MergeToml {
    /// Fail-loud validation (mirrors `ImplementToml::to_config`): non-empty `target_ref`; identity is
    /// both-or-neither (`author_name` XOR `author_email` → error).
    pub fn to_config(&self) -> Result<MergeConfig, ConfigError> {
        if let Some(t) = &self.target_ref {
            if t.trim().is_empty() {
                return Err(ConfigError::Registry(
                    "[merge].target_ref must be non-empty".into(),
                ));
            }
        }
        let author = match (&self.author_name, &self.author_email) {
            (Some(n), Some(e)) => Some(crate::merge::OperatorIdent {
                name: n.clone(),
                email: e.clone(),
            }),
            (None, None) => None,
            _ => {
                return Err(ConfigError::Registry(
                    "[merge] author_name and author_email must BOTH be set or both omitted".into(),
                ))
            }
        };
        Ok(MergeConfig {
            target_ref: self.target_ref.clone(),
            author,
        })
    }
}

fn parse_access(s: &str) -> Result<bridge_core::domain::MountAccess, ConfigError> {
    use bridge_core::domain::MountAccess;
    match s.to_ascii_lowercase().as_str() {
        "ro" => Ok(MountAccess::Ro),
        "rw" => Ok(MountAccess::Rw),
        other => Err(ConfigError::Registry(format!(
            "invalid sandbox access: {other:?} (expected ro|rw)"
        ))),
    }
}

/// The locked-vs-open invariant on raw fields, so both [`SandboxToml`] and `[verify]` share it: `locked`
/// REQUIRES network+proxy — so `compose_sandbox` is total and the "Locked ⇒ network+proxy" invariant is
/// structural (a typo'd/missing `network` can't yield a no-`--network` = full-internet container).
fn parse_egress_fields(
    egress: &str,
    network: &Option<String>,
    proxy: &Option<String>,
    no_proxy: &Option<String>,
) -> Result<bridge_core::domain::EgressPolicy, ConfigError> {
    use bridge_core::domain::EgressPolicy;
    match egress.to_ascii_lowercase().as_str() {
        "open" => Ok(EgressPolicy::Open),
        "locked" => {
            let network = network
                .clone()
                .ok_or_else(|| ConfigError::Registry("egress=locked requires network".into()))?;
            let proxy = proxy
                .clone()
                .ok_or_else(|| ConfigError::Registry("egress=locked requires proxy".into()))?;
            Ok(EgressPolicy::Locked {
                network,
                proxy,
                no_proxy: no_proxy.clone(),
            })
        }
        other => Err(ConfigError::Registry(format!(
            "invalid egress: {other:?} (expected locked|open)"
        ))),
    }
}

/// Convert the flat sandbox TOML egress into the data-carrying domain enum (delegates to the shared
/// field-level invariant).
fn parse_egress(t: &SandboxToml) -> Result<bridge_core::domain::EgressPolicy, ConfigError> {
    parse_egress_fields(&t.egress, &t.network, &t.proxy, &t.no_proxy)
}

fn agent_posture(
    agent: &AgentEntryToml,
) -> Result<bridge_core::routing::CandidatePostureV1, ConfigError> {
    use bridge_core::routing::{CandidatePostureV1, McpPostureV1, SandboxPostureV1};
    // These authorities have no normalized posture representation yet.
    if !agent.extensions.is_empty() || !agent.skills.is_empty() {
        return Err(ConfigError::Registry(
            "fallback posture equivalence is unprovable for extensions or skills".into(),
        ));
    }
    let kind = match parse_kind(agent.kind.as_deref().unwrap_or("acp"))? {
        AgentKind::Acp => "acp",
        AgentKind::Api => "api",
        AgentKind::ContainerRw => "container_rw",
    };
    // Validate MCP shape before reducing its declaration to a set.
    build_mcp_specs(&agent.mcp, &agent.id)?;
    let delivery = match resolve_mcp_delivery(
        agent.mcp_delivery.as_deref(),
        agent.cmd.as_deref(),
        !agent.mcp.is_empty(),
        &agent.id,
    )? {
        bridge_core::mcp::McpDelivery::Acp => "acp",
        bridge_core::mcp::McpDelivery::CodexNative => "codex_native",
        bridge_core::mcp::McpDelivery::KiroNative => "kiro_native",
    };
    let cwd = agent.cwd.clone().unwrap_or_else(|| ".".into());
    Ok(CandidatePostureV1 {
        kind: kind.into(),
        sandbox: agent.sandbox.as_ref().map(|sandbox| SandboxPostureV1 {
            runtime: sandbox.runtime.clone().unwrap_or_else(|| "docker".into()),
            image: sandbox.image.clone(),
            mount: sandbox.mount.clone(),
            access: sandbox.access.clone(),
            egress: sandbox.egress.clone(),
            network: sandbox.network.clone(),
            proxy: sandbox.proxy.clone(),
            no_proxy: sandbox.no_proxy.clone(),
            volumes: sandbox.volumes.clone(),
        }),
        session_cwd: agent.session_cwd.clone().unwrap_or_else(|| cwd.clone()),
        cwd,
        cmd: agent.cmd.clone(),
        args: agent.args.clone(),
        mode: agent.mode.clone(),
        mcp_delivery: delivery.into(),
        mcp: agent
            .mcp
            .iter()
            .map(|server| McpPostureV1 {
                name: server.name.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server
                    .env
                    .iter()
                    .map(|env| {
                        (
                            env.name.clone(),
                            env.value.clone(),
                            env.value_from_env.clone(),
                        )
                    })
                    .collect(),
            })
            .collect(),
    })
}

impl RegistryConfig {
    /// Freeze explicit attachments relative to the declaring config, without delivering them.
    #[allow(dead_code)]
    pub fn admit_skills(
        &self,
        declaring_config: &Path,
        checkout: &Path,
    ) -> Result<BTreeMap<String, skills::FrozenSkillSelection>, ConfigError> {
        let mut selections = BTreeMap::new();
        for agent in &self.agents {
            if selections.contains_key(&agent.id) {
                return Err(ConfigError::Registry(
                    "skills: duplicate agent id at admission".into(),
                ));
            }
            let selection = skills::admit(&agent.skills, declaring_config, checkout)?;
            selections.insert(agent.id.clone(), selection);
        }
        Ok(selections)
    }

    /// Parse a multi-agent TOML string into a `RegistryConfig`.
    /// TOML deserialization plus env-expansion of the `[delegation]` `peer_url`/`auth`
    /// strings (so a `${PEER_TOKEN}`-style secret is resolved from the environment,
    /// matching the inbound-server expectation that the auth header is already concrete).
    pub fn parse(s: &str) -> Result<Self, ConfigError> {
        let mut cfg: RegistryConfig = toml::from_str(s)?;
        for agent in &cfg.agents {
            skills::validate_declarations(&agent.skills)?;
        }
        cfg.evidence.validate().map_err(ConfigError::Registry)?;
        if let Some(d) = cfg.delegation.as_mut() {
            d.peer_url = expand_env(&d.peer_url)?;
            d.auth = expand_env(&d.auth)?;
        }
        if let Some(v) = &cfg.verify {
            if v.commands.is_some() {
                return Err(ConfigError::Registry(
                    "[verify].commands / [[verify.commands]] is removed — move them to [[languages.verify]]".into(),
                ));
            }
        }
        // F-1 item 3 (review fix): moved from `language_profiles()` to HERE so every caller of `parse`
        // — `a2a-bridge validate --config` (any scope) AND `serve`/`mcp`'s own boot preflight, which uses
        // `ValidationScope::Startup` and does NOT reach `language_profiles()` (that call is gated behind
        // `ValidationScope::Full`) — rejects the alias at the earliest common point, not just the
        // implement/run-workflow path that happens to call `language_profiles()`. A `[[languages]].
        // warm_cache` that equals `[verify].cache` would collapse the LOCKED verify volume (F-1 item 1)
        // and the warm-deps volume (F-1 item 2's new lock) onto the SAME Docker volume name for a repo —
        // both feed `verify::cache_volume_name(base, repo_canon)` — while the two paths take DIFFERENT
        // lock namespaces (`verify-`/`warm-`) that never mutually exclude each other, so a concurrent
        // verify + warm-deps fetch could still corrupt the shared volume undetected.
        if let Some(verify) = &cfg.verify {
            for lang in &cfg.languages {
                if lang.warm_cache == verify.cache {
                    return Err(ConfigError::Registry(format!(
                        "[[languages]] id={:?} warm_cache {:?} must not equal [verify].cache {:?} — a \
                         shared base collapses the locked verify volume and the warm-deps volume onto \
                         the same cache for a repo; use distinct bases",
                        lang.id, lang.warm_cache, verify.cache
                    )));
                }
            }
        }
        crate::governance_config::validate(&cfg)?;
        cfg.validate_provider_governance()?;
        Ok(cfg)
    }

    /// Snapshot validated operator mappings without provider or catalog effects.
    pub fn billing_provider_v1(
        &self,
    ) -> Result<std::sync::Arc<dyn bridge_core::accounting::BillingIdentityProviderV1>, ConfigError>
    {
        Ok(std::sync::Arc::new(BillingProviderV1::new(
            self.billing_identities_v1()?,
        )))
    }

    #[allow(dead_code)]
    pub fn billing_identities_v1(
        &self,
    ) -> Result<Vec<bridge_core::routing::BillingIdentityV1>, ConfigError> {
        self.validate_provider_governance()?;
        self.billing_identities
            .iter()
            .map(|identity| {
                Ok(bridge_core::routing::BillingIdentityV1 {
                    agent: AgentId::parse(identity.agent.clone())
                        .map_err(|error| ConfigError::Registry(error.to_string()))?,
                    effective_model: identity.model.clone(),
                    account_group: identity.account_group.clone(),
                    billing_mode: identity.billing_mode,
                })
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn fallback_chains_v1(
        &self,
    ) -> Result<Vec<bridge_core::routing::FrozenFallbackChainV1>, ConfigError> {
        self.validate_provider_governance()?;
        let agents: BTreeMap<_, _> = self
            .agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent))
            .collect();
        self.routing
            .chains
            .iter()
            .map(|chain| {
                let freeze = |candidate: &RoutingCandidateToml| {
                    Ok(bridge_core::routing::FallbackCandidateV1 {
                        agent: AgentId::parse(candidate.agent.clone())
                            .map_err(|error| ConfigError::Registry(error.to_string()))?,
                        model: candidate.model.clone(),
                        posture: agent_posture(agents[candidate.agent.as_str()])?,
                    })
                };
                Ok(bridge_core::routing::FrozenFallbackChainV1 {
                    id: chain.id.clone(),
                    source: freeze(&chain.source)?,
                    causes: chain.causes.iter().copied().collect(),
                    steps: chain
                        .steps
                        .iter()
                        .map(freeze)
                        .collect::<Result<_, ConfigError>>()?,
                })
            })
            .collect()
    }

    fn validate_provider_governance(&self) -> Result<(), ConfigError> {
        use std::collections::{BTreeMap, BTreeSet};
        let agents: BTreeMap<_, _> = self
            .agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent))
            .collect();
        let valid = |name: &str, value: &str| {
            (value.is_empty() || value.trim() != value).then(|| {
                ConfigError::Registry(format!(
                    "{name} must be non-empty without leading/trailing whitespace"
                ))
            })
        };
        let mut ids = BTreeSet::new();
        let mut cause_sources = BTreeSet::new();
        // This graph is used solely to reject cycles, never to compile or select steps.
        let mut graph: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for chain in &self.routing.chains {
            if let Some(error) = valid("fallback chain id", &chain.id) {
                return Err(error);
            }
            if !ids.insert(&chain.id) || chain.causes.is_empty() || chain.steps.is_empty() {
                return Err(ConfigError::Registry(
                    "fallback chains require unique ids, causes and non-empty steps".into(),
                ));
            }
            let source_key = (chain.source.agent.clone(), chain.source.model.clone());
            for cause in &chain.causes {
                if !cause_sources.insert((source_key.clone(), *cause)) {
                    return Err(ConfigError::Registry(
                        "overlapping fallback causes for the same source".into(),
                    ));
                }
            }
            let mut seen = BTreeSet::new();
            let mut previous = source_key;
            let mut source_posture = None;
            for candidate in std::iter::once(&chain.source).chain(&chain.steps) {
                for (name, value) in [
                    ("fallback agent", &candidate.agent),
                    ("fallback model", &candidate.model),
                ] {
                    if let Some(error) = valid(name, value) {
                        return Err(error);
                    }
                }
                if !seen.insert(candidate) {
                    return Err(ConfigError::Registry(
                        "duplicate or cyclic fallback step".into(),
                    ));
                }
                let agent = agents.get(candidate.agent.as_str()).ok_or_else(|| {
                    ConfigError::Registry(format!(
                        "fallback agent {:?} is unknown",
                        candidate.agent
                    ))
                })?;
                // Admission is offline: only exact operator-declared models are known here.
                // Live catalog validation and dispatch belong to C2.
                if agent.model.as_deref() != Some(&candidate.model)
                    && !agent.fallback_models.contains(&candidate.model)
                {
                    return Err(ConfigError::Registry(format!(
                        "fallback model {:?} is unknown for agent {:?}; declare model or fallback_models",
                        candidate.model, candidate.agent,
                    )));
                }
                let posture = agent_posture(agent)?;
                if let Some(source) = &source_posture {
                    if source != &posture {
                        return Err(ConfigError::Registry(
                            "fallback normalized posture must equal source posture".into(),
                        ));
                    }
                    let key = (candidate.agent.clone(), candidate.model.clone());
                    graph.entry(previous).or_default().push(key.clone());
                    previous = key;
                } else {
                    source_posture = Some(posture);
                }
            }
        }
        fn cyclic(
            node: &(String, String),
            graph: &BTreeMap<(String, String), Vec<(String, String)>>,
            visiting: &mut BTreeSet<(String, String)>,
            done: &mut BTreeSet<(String, String)>,
        ) -> bool {
            if done.contains(node) {
                return false;
            }
            if !visiting.insert(node.clone()) {
                return true;
            }
            let result = graph.get(node).is_some_and(|targets| {
                targets
                    .iter()
                    .any(|target| cyclic(target, graph, visiting, done))
            });
            visiting.remove(node);
            done.insert(node.clone());
            result
        }
        let mut visiting = BTreeSet::new();
        let mut done = BTreeSet::new();
        if graph
            .keys()
            .any(|node| cyclic(node, &graph, &mut visiting, &mut done))
        {
            return Err(ConfigError::Registry(
                "fallback chains must not form a cycle".into(),
            ));
        }
        let mut identities = BTreeSet::new();
        for identity in &self.billing_identities {
            for (name, value) in [
                ("billing identity agent", identity.agent.as_str()),
                ("billing identity model", identity.model.as_str()),
                (
                    "billing identity account_group",
                    identity.account_group.as_str(),
                ),
            ] {
                if let Some(error) = valid(name, value) {
                    return Err(error);
                }
            }
            if !agents.contains_key(identity.agent.as_str()) {
                return Err(ConfigError::Registry(format!(
                    "billing identity agent {:?} is unknown",
                    identity.agent
                )));
            }
            if !identities.insert((identity.agent.as_str(), identity.model.as_str())) {
                return Err(ConfigError::Registry(
                    "duplicate billing identity mapping".into(),
                ));
            }
        }
        Ok(())
    }

    /// Pure syntax validation for the separately held provider-effect key.
    /// Runtime custody checks deliberately happen only at an effect-bearing
    /// entrypoint, never during `validate` or ordinary TOML parsing.
    pub fn provider_effect_key_path(&self) -> Result<Option<PathBuf>, ConfigError> {
        let Some(security) = &self.security else {
            return Ok(None);
        };
        let path = PathBuf::from(&security.provider_effect_key_file);
        if security.provider_effect_key_file.is_empty()
            || !path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            return Err(ConfigError::Registry(
                "[security].provider_effect_key_file must be a normalized absolute path".into(),
            ));
        }
        Ok(Some(path))
    }

    pub fn batch_config(&self) -> Result<Option<BatchConfig>, ConfigError> {
        let Some(batch) = &self.batch else {
            return Ok(None);
        };
        if batch.max_concurrent == 0 {
            return Err(ConfigError::Registry(
                "[batch] max_concurrent must be >= 1".into(),
            ));
        }
        let default_concurrency = match batch.default_concurrency {
            None => batch.max_concurrent,
            Some(0) => {
                return Err(ConfigError::Registry(
                    "[batch] default_concurrency must be >= 1".into(),
                ));
            }
            Some(n) => n.min(batch.max_concurrent),
        };
        Ok(Some(BatchConfig {
            max_concurrent: batch.max_concurrent,
            default_concurrency,
        }))
    }

    pub fn metrics_config(&self) -> Result<MetricsConfig, ConfigError> {
        for exporter in &self.metrics.exporters {
            if exporter != "prometheus" {
                return Err(ConfigError::Registry(format!(
                    "unsupported [metrics].exporters value {exporter:?}"
                )));
            }
        }
        Ok(MetricsConfig {
            enabled: self.metrics.enabled,
            prometheus: self.metrics.exporters.iter().any(|e| e == "prometheus"),
            turn_log: self.metrics.turn_log,
        })
    }

    pub fn traces_config(&self) -> Result<TracesConfig, ConfigError> {
        let limits = [
            ("journal_max_bytes", self.traces.journal_max_bytes),
            ("journal_max_events", self.traces.journal_max_events),
            ("artifact_max_bytes", self.traces.artifact_max_bytes),
            ("max_task_turns", self.traces.max_task_turns),
        ];
        for (name, value) in limits {
            if value == 0 {
                return Err(ConfigError::Registry(format!(
                    "[traces].{name} must be > 0"
                )));
            }
        }

        Ok(TracesConfig {
            enabled: self.traces.enabled,
            journal_max_bytes: self.traces.journal_max_bytes,
            journal_max_events: self.traces.journal_max_events,
            artifact_max_bytes: self.traces.artifact_max_bytes,
            max_task_turns: self.traces.max_task_turns,
        })
    }

    pub fn language_profiles(
        &self,
    ) -> Result<Vec<bridge_core::profile::LanguageProfile>, ConfigError> {
        // F-1 item 3's `warm_cache`/`[verify].cache` alias rejection lives in `RegistryConfig::parse`
        // (review fix — moved out of here so `serve`/`mcp`'s `ValidationScope::Startup` boot preflight,
        // which never reaches this method, still rejects it). Any `RegistryConfig` reaching this method
        // already passed through `parse`, so there is nothing left to check here.
        self.languages
            .iter()
            .map(LanguageToml::to_profile)
            .collect()
    }

    /// Parse each `[[workflows]]` entry: load prompt files from `base`, cross-check
    /// every `node.agent` against the declared `[[agents]]`, validate the DAG.
    /// Any failure is loud (`Err(ConfigError::Registry(...))`).
    pub fn load_workflows(
        &self,
        base: &std::path::Path,
    ) -> Result<
        std::collections::HashMap<
            bridge_core::ids::WorkflowId,
            std::sync::Arc<bridge_workflow::graph::WorkflowGraph>,
        >,
        ConfigError,
    > {
        use bridge_core::ids::{AgentId, NodeId, WorkflowId};
        use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};

        let agent_ids: std::collections::HashSet<&str> =
            self.agents.iter().map(|a| a.id.as_str()).collect();
        // E8a: resolve the named-prompt registry ONCE before the node loop (fail-fast; dup-id rejected).
        let prompt_registry = resolve_prompt_registry(&self.prompts, base)?;
        let available_ids = || -> String {
            prompt_registry
                .keys()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut map = std::collections::HashMap::new();
        for w in &self.workflows {
            let id = WorkflowId::parse(w.id.clone())
                .map_err(|e| ConfigError::Registry(format!("workflow id {:?}: {e:?}", w.id)))?;
            if map.contains_key(&id) {
                return Err(ConfigError::Registry(format!(
                    "duplicate workflow id {:?}",
                    w.id
                )));
            }
            let mut nodes = Vec::with_capacity(w.nodes.len());
            for n in &w.nodes {
                if !agent_ids.contains(n.agent.as_str()) {
                    return Err(ConfigError::Registry(format!(
                        "workflow {} node {} references unknown agent {:?}",
                        w.id, n.id, n.agent
                    )));
                }
                let agent = self
                    .agents
                    .iter()
                    .find(|a| a.id == n.agent)
                    .expect("known agent");
                if agent.kind.as_deref() == Some("api") && (n.effort.is_some() || n.mode.is_some())
                {
                    return Err(ConfigError::Registry(format!(
                        "workflow {} node {}: api supports model only; effort/mode overrides are unsupported",
                        w.id, n.id
                    )));
                }
                // E8a: a node's prompt comes from EXACTLY ONE source: registry id, prompt file,
                // or inline text.
                let tpl = match (&n.prompt, &n.prompt_file, &n.prompt_text) {
                    (Some(id_str), None, None) => {
                        let id =
                            bridge_core::ids::PromptId::parse(id_str.clone()).map_err(|_| {
                                ConfigError::Registry(format!(
                                    "workflow {} node {} prompt id {:?} is invalid",
                                    w.id, n.id, id_str
                                ))
                            })?;
                        prompt_registry
                            .get(&id)
                            .map(|r| r.template.clone())
                            .ok_or_else(|| {
                                ConfigError::Registry(format!(
                                    "workflow {} node {} references unknown prompt {:?}; available: [{}]",
                                    w.id,
                                    n.id,
                                    id_str,
                                    available_ids()
                                ))
                            })?
                    }
                    (None, Some(path), None) => {
                        std::fs::read_to_string(base.join(path)).map_err(|e| {
                            ConfigError::Registry(format!(
                                "workflow {} node {} prompt_file {:?}: {e}",
                                w.id, n.id, path
                            ))
                        })?
                    }
                    (None, None, Some(text)) => text.clone(),
                    (None, None, None) => {
                        return Err(ConfigError::Registry(format!(
                            "workflow {} node {} must set one of `prompt`, `prompt_file`, or `prompt_text`",
                            w.id, n.id
                        )))
                    }
                    _ => {
                        return Err(ConfigError::Registry(format!(
                            "workflow {} node {} must set exactly one of `prompt`, `prompt_file`, or `prompt_text`",
                            w.id, n.id
                        )))
                    }
                };
                nodes.push(WorkflowNode {
                    model: n.model.clone(),
                    effort: n.effort,
                    mode: n.mode.clone(),
                    id: NodeId::parse(n.id.clone())
                        .map_err(|e| ConfigError::Registry(format!("node id {:?}: {e:?}", n.id)))?,
                    agent: AgentId::parse(n.agent.clone()).map_err(|e| {
                        ConfigError::Registry(format!("node agent {:?}: {e:?}", n.agent))
                    })?,
                    prompt_template: tpl,
                    inputs: n
                        .inputs
                        .iter()
                        .map(|i| NodeId::parse(i.clone()))
                        .collect::<Result<_, _>>()
                        .map_err(|e| {
                            ConfigError::Registry(format!("workflow {} input id: {e:?}", w.id))
                        })?,
                    retry: n
                        .retry
                        .as_ref()
                        .map(|r| bridge_workflow::graph::RetryPolicy {
                            max_attempts: r.max_attempts,
                            backoff_ms: r.backoff_ms,
                            backoff_cap_ms: r.backoff_cap_ms,
                        }),
                    harvest_sanitization: Some(n.harvest_sanitization.unwrap_or_default()),
                });
            }
            let g = WorkflowGraph {
                id: id.clone(),
                nodes,
                panel: w
                    .panel
                    .as_ref()
                    .map(|p| bridge_workflow::graph::PanelConfig {
                        weights: p.weights.clone(),
                    }),
                controls: w.execution_controls()?,
            };
            g.validate()
                .map_err(|e| ConfigError::Registry(format!("workflow {} invalid: {e:?}", w.id)))?;
            map.insert(id, std::sync::Arc::new(g));
        }
        Ok(map)
    }

    /// Convert this parsed config into a `RegistrySnapshot` with typed domain values.
    pub fn into_snapshot(self) -> Result<RegistrySnapshot, ConfigError> {
        crate::governance_config::refuse_staged_execution(&self)?;
        self.into_validation_snapshot()
    }

    /// Pure snapshot for validators only; provider-capable entrances use `into_snapshot`.
    pub(crate) fn into_validation_snapshot(self) -> Result<RegistrySnapshot, ConfigError> {
        self.validation_snapshot()
    }

    pub(crate) fn validation_snapshot(&self) -> Result<RegistrySnapshot, ConfigError> {
        crate::governance_config::validate(self)?;
        if self.agents.iter().any(|agent| !agent.skills.is_empty()) {
            return Err(ConfigError::Registry(
                "skills are unsupported by this registry entrance until frozen delivery is wired"
                    .into(),
            ));
        }
        let billing_identities = self.billing_identities_v1()?;
        if let Some(implement) = &self.implement {
            implement.clone_config_policy()?;
        }
        // The watchdog is PER-AGENT only; a top-level `[watchdog]` table would be a silent no-op
        // (every `AcpConfig.watchdog` stays `None`). Reject it so an operator isn't misled.
        if self.watchdog.is_some() {
            return Err(ConfigError::Registry(
                "top-level [watchdog] is not supported; configure it per agent as [agents.watchdog]"
                    .to_string(),
            ));
        }
        // The global cwd-gate root; captured before `self.agents` is moved by the loop below.
        let allowed_cwd_root = self.allowed_cwd_root.clone();
        // `allowed_cmds`: use the explicit list if provided; otherwise default to the union of all
        // entry cmds. S0 (dual-review): for a SANDBOXED entry the spawned program is the RUNTIME
        // (`sb.runtime()`), not `cmd` (the inner cli) — so default on the runtime, else the entry would
        // self-reject at the snapshot-layer S3 allowlist.
        let allowed_cmds =
            match &self.registry {
                Some(r) if !r.allowed_cmds.is_empty() => r.allowed_cmds.clone(),
                _ => {
                    let mut v: Vec<String> =
                        self.agents
                            .iter()
                            .filter_map(|a| match &a.sandbox {
                                Some(sb) => Some(sb.runtime.clone().unwrap_or_else(|| {
                                    bridge_core::domain::DEFAULT_RUNTIME.into()
                                })),
                                None => a.cmd.clone(),
                            })
                            .collect();
                    v.sort();
                    v.dedup();
                    v
                }
            };

        let mut entries = Vec::with_capacity(self.agents.len());
        for a in &self.agents {
            let id =
                AgentId::parse(a.id.clone()).map_err(|e| ConfigError::Registry(e.to_string()))?;
            if a.pre_authenticated && a.auth_method.is_some() {
                return Err(ConfigError::Registry(format!(
                    "agent {:?}: pre_authenticated=true cannot be combined with auth_method",
                    id.as_str()
                )));
            }
            let effort = a.effort.as_deref().map(parse_effort).transpose()?;
            if a.fallback_models
                .iter()
                .any(|model| model.is_empty() || model.trim() != model)
            {
                return Err(ConfigError::Registry(format!(
                    "agent {:?}: fallback_models entries must be non-empty raw model ids without leading/trailing whitespace",
                    id.as_str()
                )));
            }
            let kind = match a.kind.as_deref() {
                Some(s) => parse_kind(s)?,
                None => AgentKind::default(),
            };
            if matches!(kind, AgentKind::Api) && a.pre_authenticated {
                return Err(ConfigError::Registry(format!(
                    "api agent {:?}: pre_authenticated is only valid for ACP process agents",
                    id.as_str()
                )));
            }
            // Parse-shape guard: per-kind cmd/base_url requirements. Placed before
            // `a.cmd`/`a.id` are moved into the constructed entry below.
            match kind {
                AgentKind::Acp if a.cmd.is_none() => {
                    return Err(ConfigError::Registry(format!(
                        "acp agent {:?} requires cmd",
                        id.as_str()
                    )));
                }
                AgentKind::Api if a.base_url.is_none() => {
                    return Err(ConfigError::Registry(format!(
                        "api agent {:?} requires base_url",
                        id.as_str()
                    )));
                }
                AgentKind::Api if a.cmd.is_some() => {
                    return Err(ConfigError::Registry(format!(
                        "api agent {:?} must not set cmd",
                        id.as_str()
                    )));
                }
                _ => {}
            }
            // Build the typed sandbox + S2 (mount == allowed_cwd_root). Stored NORMALIZED so the
            // snapshot-layer volume check (S6) compares like-for-like.
            // BOOT-FIXED (Codex): the live cwd gate reads `allowed_cwd_root` copied into InboundServer
            // ONCE at boot (main.rs ~1024); hot-reload re-applies only the RegistrySnapshot, not the
            // server root — so a sandbox mount/root change needs a RESTART. This S2 re-fires only where
            // `into_snapshot` runs (today the sole ConfigSource); a future 2nd source must re-thread it.
            let sandbox = match &a.sandbox {
                None => None,
                Some(sb) => {
                    let root = allowed_cwd_root.as_deref().ok_or_else(|| {
                        ConfigError::Registry(format!(
                            "sandboxed agent {:?} requires allowed_cwd_root",
                            id.as_str()
                        ))
                    })?;
                    let mount_n = bridge_core::SessionCwd::parse(&sb.mount)
                        .map_err(|e| ConfigError::Registry(format!("sandbox mount: {e:?}")))?;
                    let root_n = bridge_core::SessionCwd::parse(root)
                        .map_err(|e| ConfigError::Registry(format!("allowed_cwd_root: {e:?}")))?;
                    if mount_n.as_str() != root_n.as_str() {
                        return Err(ConfigError::Registry(format!(
                            "sandbox mount {:?} must equal allowed_cwd_root {:?}",
                            sb.mount, root
                        )));
                    }
                    Some(bridge_core::domain::SandboxConfig {
                        runtime: sb.runtime.clone(),
                        image: sb.image.clone(),
                        mount: mount_n.as_str().to_string(), // NORMALIZED
                        access: parse_access(&sb.access)?,
                        egress: parse_egress(sb)?,
                        volumes: sb.volumes.clone(),
                    })
                }
            };
            // MCP servers + delivery channel (ADR-0028). Validate {cwd} templating; resolve the
            // delivery from cmd basename (override via `mcp_delivery`).
            let mcp = build_mcp_specs(&a.mcp, id.as_str())?;
            let mcp_delivery = resolve_mcp_delivery(
                a.mcp_delivery.as_deref(),
                a.cmd.as_deref(),
                !mcp.is_empty(),
                id.as_str(),
            )?;
            if !matches!(mcp_delivery, bridge_core::mcp::McpDelivery::Acp)
                && mcp
                    .iter()
                    .flat_map(|server| &server.env)
                    .any(|(_, value)| value.is_secret())
            {
                return Err(ConfigError::Registry(format!(
                    "agent {:?}: value_from_env MCP bindings require mcp_delivery=\"acp\"",
                    id.as_str()
                )));
            }
            // kiro MCP is host-only: the bridge writes ~/.kiro/agents/<name>.json on the HOST and points
            // kiro at it via `--agent`; a containerized kiro has its own home, so the config wouldn't reach
            // it (ADR-0028). Reject the combination rather than silently delivering nothing.
            if matches!(mcp_delivery, bridge_core::mcp::McpDelivery::KiroNative)
                && sandbox.is_some()
                && !mcp.is_empty()
            {
                return Err(ConfigError::Registry(format!(
                    "agent {:?}: kiro MCP delivery is host-only — remove [agents.sandbox] (kiro reads \
                     ~/.kiro/agents on the host), or use claude/codex for a containerized agent",
                    id.as_str()
                )));
            }
            if a.host_fallback_eligible && (!matches!(kind, AgentKind::Acp) || sandbox.is_some()) {
                return Err(ConfigError::Registry(format!(
                    "agent {:?}: host_fallback_eligible=true requires an unsandboxed kind=acp target",
                    id.as_str()
                )));
            }
            // `/rename` is a slash command of the codex adapter alone. Any other adapter would
            // hand the text to its model as the session's first prompt.
            if a.rename_new_sessions && !cmd_is_codex_acp(a.cmd.as_deref()) {
                return Err(ConfigError::Registry(format!(
                    "agent {:?}: rename_new_sessions=true requires cmd \"codex-acp\"",
                    id.as_str()
                )));
            }
            let watchdog = match &a.watchdog {
                None => None,
                Some(wd) => {
                    if wd.idle_timeout_secs == 0 {
                        return Err(ConfigError::Registry(format!(
                            "agent {:?}: watchdog idle_timeout_secs must be > 0",
                            id.as_str()
                        )));
                    }
                    if wd.hard_wall_clock_secs == 0 {
                        return Err(ConfigError::Registry(format!(
                            "agent {:?}: watchdog hard_wall_clock_secs must be > 0",
                            id.as_str()
                        )));
                    }
                    // Cap at 30 days: a turn timeout above this is a config typo, and an
                    // unbounded value would overflow `Instant + Duration` and panic the watchdog
                    // task (the deadline math in acp_backend).
                    const WATCHDOG_MAX_SECS: u64 = 30 * 24 * 3600;
                    if wd.idle_timeout_secs > WATCHDOG_MAX_SECS
                        || wd.hard_wall_clock_secs > WATCHDOG_MAX_SECS
                    {
                        return Err(ConfigError::Registry(format!(
                            "agent {:?}: watchdog timeouts must be <= {WATCHDOG_MAX_SECS}s (30 days)",
                            id.as_str()
                        )));
                    }
                    Some(bridge_core::domain::WatchdogConfig {
                        idle_timeout: std::time::Duration::from_secs(wd.idle_timeout_secs),
                        hard_wall_clock: std::time::Duration::from_secs(wd.hard_wall_clock_secs),
                    })
                }
            };
            let liveness = match &a.liveness {
                None => None,
                Some(liveness) => liveness.to_config(id.as_str())?,
            };
            entries.push(AgentEntry {
                id,
                cmd: a.cmd.clone(),
                base_url: a.base_url.clone(),
                api_key_env: a.api_key_env.clone(),
                args: a.args.clone(),
                kind,
                model_provider: a.model_provider.clone(),
                model: a.model.clone(),
                effort,
                mode: a.mode.clone(),
                preflight: a.preflight,
                fallback_models: a.fallback_models.clone(),
                cwd: a.cwd.clone(),
                session_cwd: a.session_cwd.clone(),
                sandbox,
                watchdog,
                liveness,
                mcp,
                mcp_delivery,
                auth_method: a.auth_method.clone(),
                pre_authenticated: a.pre_authenticated,
                host_fallback_eligible: a.host_fallback_eligible,
                rename_new_sessions: a.rename_new_sessions,
                name: a.name.clone(),
                description: a.description.clone(),
                tags: a.tags.clone(),
                version: a.version.clone(),
                extensions: a.extensions.clone(),
            });
        }

        let default = AgentId::parse(self.default.clone())
            .map_err(|e| ConfigError::Registry(e.to_string()))?;

        Ok(RegistrySnapshot {
            billing_identities,
            default,
            entries,
            allowed_cmds,
        })
    }
}

enum BillingProviderInner {
    Static(std::sync::RwLock<Vec<bridge_core::routing::BillingIdentityV1>>),
    Registry(std::sync::Arc<bridge_registry::registry::Registry>),
}

/// Shared by one-shot accounting and serve. Each lookup copies an identity; existing
/// attempts therefore retain their generation even when this provider is reloaded.
/// In `serve`, backed directly by the live `Registry` so billing identities and registry
/// slots/entries publish in a single atomic `ArcSwap::store` (Issue #212).
pub struct BillingProviderV1(BillingProviderInner);
impl BillingProviderV1 {
    pub fn new(identities: Vec<bridge_core::routing::BillingIdentityV1>) -> Self {
        Self(BillingProviderInner::Static(std::sync::RwLock::new(
            identities,
        )))
    }

    pub fn from_registry(registry: std::sync::Arc<bridge_registry::registry::Registry>) -> Self {
        Self(BillingProviderInner::Registry(registry))
    }

    pub async fn apply(
        &self,
        registry: &dyn bridge_core::ports::AgentRegistry,
        snapshot: RegistrySnapshot,
    ) -> Result<(), bridge_core::error::BridgeError> {
        match &self.0 {
            BillingProviderInner::Registry(_) => registry.apply(snapshot).await,
            BillingProviderInner::Static(lock) => {
                let mut identities = snapshot.billing_identities.clone();
                let mut apply = registry.apply(snapshot);
                // Serialize billing lookups with each apply poll. No lock crosses an await:
                // pending leaves the old generation, success publishes both before unlocking,
                // and validation failure retains both. Registry apply publishes in one poll.
                futures::future::poll_fn(|cx| {
                    let mut current = lock.write().unwrap();
                    let result = std::future::Future::poll(apply.as_mut(), cx);
                    if matches!(result, std::task::Poll::Ready(Ok(()))) {
                        *current = std::mem::take(&mut identities);
                    }
                    result
                })
                .await
            }
        }
    }
}
impl bridge_core::accounting::BillingIdentityProviderV1 for BillingProviderV1 {
    fn identity(
        &self,
        agent: &str,
        model: Option<&str>,
    ) -> Option<bridge_core::accounting::BillingIdentityV1> {
        match &self.0 {
            BillingProviderInner::Registry(registry) => {
                use bridge_core::ports::AgentRegistry;
                registry
                    .billing_snapshot()
                    .and_then(|snap| snap.identity(agent, model))
            }
            BillingProviderInner::Static(lock) => {
                let identities = lock.read().unwrap();
                let identity = identities.iter().find(|identity| {
                    identity.agent.as_str() == agent
                        && Some(identity.effective_model.as_str()) == model
                })?;
                Some(bridge_core::accounting::BillingIdentityV1 {
                    account_group: identity.account_group.clone(),
                    billing_mode: match identity.billing_mode {
                        bridge_core::routing::BillingModeV1::Metered => "metered",
                        bridge_core::routing::BillingModeV1::Subscription => "subscription",
                    }
                    .into(),
                })
            }
        }
    }

    fn accepts_registry_snapshot(&self) -> bool {
        matches!(self.0, BillingProviderInner::Registry(_))
    }
}

impl LanguageToml {
    pub fn to_profile(&self) -> Result<bridge_core::profile::LanguageProfile, ConfigError> {
        if self.verify.is_empty() {
            return Err(ConfigError::Registry(format!(
                "[[languages]] id={:?} needs at least one [[languages.verify]] command",
                self.id
            )));
        }
        Ok(bridge_core::profile::LanguageProfile::from_parts(
            self.id.clone(),
            self.fetch.clone(),
            self.warm_cache.clone(),
            self.dep_cache_path.clone(),
            self.verify_cache_path.clone(),
            map_pairs(&self.fetch_env),
            map_pairs(&self.lsp_env),
            map_pairs(&self.writer_env),
            map_pairs(&self.verify_env),
            self.image.clone(),
            self.verify
                .iter()
                .map(|v| bridge_core::profile::VerifyCommand {
                    name: v.name.clone(),
                    cmd: v.cmd.clone(),
                    gate: v.gate,
                })
                .collect(),
        ))
    }
}

fn map_pairs(m: &Option<std::collections::BTreeMap<String, String>>) -> Vec<(String, String)> {
    m.as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// Parse an effort-level string into the `Effort` enum.
/// Valid inputs: "minimal", "low", "medium", "high", "xhigh", "max" (case-insensitive).
fn parse_effort(s: &str) -> Result<Effort, ConfigError> {
    s.parse::<Effort>().map_err(ConfigError::Registry)
}

/// Parse the adapter-kind string into `AgentKind`. None → Acp (back-compat).
fn parse_kind(s: &str) -> Result<AgentKind, ConfigError> {
    Ok(match s {
        "acp" => AgentKind::Acp,
        "api" => AgentKind::Api,
        "container_rw" => AgentKind::ContainerRw,
        other => {
            return Err(ConfigError::Registry(format!(
                "invalid kind: {other:?} (expected acp|api|container_rw)"
            )));
        }
    })
}

// ---------------------------------------------------------------------------
// FileConfigSource — the File `ConfigSource` adapter (Task 8 / Increment 3b).
//
// `load()` reads + parses the TOML at `path` into a `RegistrySnapshot` (via the
// Task-7 `RegistryConfig::parse` → `into_snapshot` pipeline). `watch()` returns a
// stream that fires whenever the file changes on disk.
//
// The four must-haves for a robust file watch:
//   (a) PARENT-DIR watch — editors save by atomic-rename (write `.tmp`, rename over
//       the target), which gives the file a NEW inode; a file-inode watch goes stale
//       and silently misses the edit. Watching the parent directory survives this.
//   (b) DEBOUNCE — one logical save can emit several fs events; we coalesce a burst
//       into a single re-load with a short settle window.
//   (c) WATCHER KEPT ALIVE — `notify::RecommendedWatcher` stops delivering events the
//       moment it is dropped, so it MUST be moved into (and live for the whole life of)
//       the spawned task.
//   (d) KEEP-LAST-GOOD — a transient parse failure (e.g. a half-written file) MUST NOT
//       tear the stream down; we log and skip emitting, leaving the consumer on the
//       last good snapshot.
// ---------------------------------------------------------------------------

/// File-backed [`ConfigSource`](bridge_core::ports::ConfigSource): loads a
/// `RegistrySnapshot` from a TOML file and watches its parent directory for edits.
pub struct FileConfigSource {
    path: std::path::PathBuf,
    // Outer None is the generic, staged entrance; Some(None) freezes uncapped serve.
    served_policy: Option<Option<[u8; 32]>>,
    // Exact bytes already loaded into the live startup registry, when known.
    initial_bytes: Option<Vec<u8>>,
    #[cfg(test)]
    on_failure: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

enum ReloadSnapshot {
    Ready(RegistrySnapshot),
    GovernanceRefused,
    Failed,
}

impl FileConfigSource {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            served_policy: None,
            initial_bytes: None,
            #[cfg(test)]
            on_failure: None,
        }
    }

    pub fn served(
        path: impl Into<std::path::PathBuf>,
        policy: Option<[u8; 32]>,
        initial_bytes: Vec<u8>,
    ) -> Self {
        let mut source = Self::new(path);
        source.served_policy = Some(policy);
        source.initial_bytes = Some(initial_bytes);
        source
    }

    #[cfg(test)]
    fn with_initial_bytes(path: impl Into<std::path::PathBuf>, initial_bytes: Vec<u8>) -> Self {
        let mut source = Self::new(path);
        source.initial_bytes = Some(initial_bytes);
        source
    }

    #[cfg(test)]
    fn with_failure_signal(mut self, tx: tokio::sync::mpsc::UnboundedSender<()>) -> Self {
        self.on_failure = Some(tx);
        self
    }

    fn admit_snapshot(
        cfg: RegistryConfig,
        frozen: Option<Option<[u8; 32]>>,
    ) -> Result<RegistrySnapshot, ConfigError> {
        match frozen {
            None => cfg.into_snapshot(),
            Some(digest) => {
                crate::governance_config::admit_reload(&cfg, digest)?;
                crate::governance_config::served_direct_snapshot(&cfg)
            }
        }
    }

    /// Read + parse the TOML at `path` into a `RegistrySnapshot`. Shared by `load()`
    /// and the watch task's re-load. `None` on read/parse failure (so the watch task
    /// can keep-last-good); `load()` maps the failure to a `BridgeError` instead.
    #[cfg(test)]
    async fn try_load(path: &std::path::Path) -> Option<RegistrySnapshot> {
        match Self::try_load_policy(path, None).await {
            ReloadSnapshot::Ready(snapshot) => Some(snapshot),
            _ => None,
        }
    }

    #[cfg(test)]
    async fn try_load_policy(
        path: &std::path::Path,
        frozen: Option<Option<[u8; 32]>>,
    ) -> ReloadSnapshot {
        let raw_bytes = tokio::fs::read(path).await.ok();
        Self::try_load_policy_bytes(raw_bytes.as_deref(), frozen)
    }

    fn try_load_policy_bytes(
        raw_bytes: Option<&[u8]>,
        frozen: Option<Option<[u8; 32]>>,
    ) -> ReloadSnapshot {
        let Some(raw) = raw_bytes.and_then(|bytes| std::str::from_utf8(bytes).ok()) else {
            return ReloadSnapshot::Failed;
        };
        let cfg = match RegistryConfig::parse(raw) {
            Ok(cfg) => cfg,
            Err(error) => {
                tracing::error!(%error, "config reload refused; retaining last-good configuration");
                return ReloadSnapshot::Failed;
            }
        };
        if let Some(digest) = frozen {
            if let Err(error) = crate::governance_config::admit_reload(&cfg, digest) {
                eprintln!("a2a-bridge: {error}");
                return ReloadSnapshot::GovernanceRefused;
            }
        }
        match Self::admit_snapshot(cfg, frozen) {
            Ok(snapshot) => ReloadSnapshot::Ready(snapshot),
            Err(error) => {
                tracing::error!(%error, "config reload refused; retaining last-good configuration");
                ReloadSnapshot::Failed
            }
        }
    }
}

fn is_relevant_config_event(ev: &notify::Event, filter_name: Option<&std::ffi::OsStr>) -> bool {
    // Under parallel macOS FSEvents load, fseventsd may coalesce/drop events and emit
    // `Flag::Rescan` with `[parent_dir]` in `ev.paths`. Never drop rescan signals based on path.
    if ev.need_rescan() {
        return true;
    }
    // Ignore read/open access noise and non-permission metadata (e.g. Spotlight/xattr/atime),
    // while keeping `Access(Close(Write))` (Linux IN_CLOSE_WRITE) and permission/ownership
    // metadata changes (`chmod`/`chown` recovery) so byte comparison suppresses redundant reloads.
    if matches!(
        ev.kind,
        notify::EventKind::Access(
            notify::event::AccessKind::Open(_)
                | notify::event::AccessKind::Read
                | notify::event::AccessKind::Close(
                    notify::event::AccessMode::Read | notify::event::AccessMode::Execute
                )
        ) | notify::EventKind::Modify(notify::event::ModifyKind::Metadata(
            notify::event::MetadataKind::Extended
                | notify::event::MetadataKind::Other
                | notify::event::MetadataKind::AccessTime
        ))
    ) {
        return false;
    }
    match filter_name {
        Some(name) => ev.paths.is_empty() || ev.paths.iter().any(|p| p.file_name() == Some(name)),
        None => true,
    }
}

/// Wait for `debounce` of quiet on `raw_rx`, bounded by `max_wait`.
///
/// Returns `true` if a signal was consumed right as the clock crossed `max_wait` and must be
/// carried into the next reload pass rather than dropped.
async fn wait_quiet_debounce(
    raw_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    debounce: std::time::Duration,
    max_wait: std::time::Duration,
) -> bool {
    wait_quiet_debounce_with_clock(raw_rx, debounce, max_wait, tokio::time::Instant::now).await
}

async fn wait_quiet_debounce_with_clock(
    raw_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    debounce: std::time::Duration,
    max_wait: std::time::Duration,
    mut now_fn: impl FnMut() -> tokio::time::Instant,
) -> bool {
    use std::future::Future;

    if debounce.is_zero() || max_wait.is_zero() {
        return false;
    }
    let start = now_fn();
    let max_deadline = start + max_wait;
    let mut deadline = (start + debounce).min(max_deadline);

    let max_sleep = tokio::time::sleep_until(max_deadline);
    tokio::pin!(max_sleep);
    let quiet_sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(quiet_sleep);
    let mut rx_closed = false;

    std::future::poll_fn(|cx| loop {
        let now = now_fn();
        // Absolute clock cap always takes precedence before polling timers or `raw_rx`.
        // Checking `now >= max_deadline` directly avoids Tokio's 1 ms timer-wheel tick
        // rounding from letting `raw_rx` consume signals at or after the cap.
        if now >= max_deadline || max_sleep.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(false);
        }

        let quiet_ready = now >= deadline || quiet_sleep.as_mut().poll(cx).is_ready();

        if !rx_closed {
            // Recheck the absolute clock right before polling `raw_rx` in case this task was
            // descheduled between the timer poll and channel poll.
            if now_fn() >= max_deadline {
                return std::task::Poll::Ready(false);
            }

            // Single non-blocking `poll_recv` (never parks the executor thread like
            // `try_recv()` can when a sender has reserved a slot and been descheduled).
            // At the quiet boundary, inspect the queue unconstrained so an exhausted Tokio
            // task coop budget cannot falsely return Pending and skip a queued extension.
            let recv_poll = if quiet_ready {
                std::pin::Pin::new(&mut tokio::task::coop::unconstrained(std::future::poll_fn(
                    |cx| raw_rx.poll_recv(cx),
                )))
                .poll(cx)
            } else {
                raw_rx.poll_recv(cx)
            };

            match recv_poll {
                std::task::Poll::Ready(Some(())) => {
                    let recv_now = now_fn();
                    if recv_now >= max_deadline {
                        // Signal was consumed as the clock crossed `max_deadline`: honor the
                        // cap now AND carry the signal into the next reload pass.
                        return std::task::Poll::Ready(true);
                    }
                    let next_deadline = (recv_now + debounce).min(max_deadline);
                    if next_deadline > deadline {
                        deadline = next_deadline;
                        quiet_sleep.as_mut().reset(deadline);
                    }
                    continue;
                }
                std::task::Poll::Ready(None) => {
                    rx_closed = true;
                }
                std::task::Poll::Pending => {}
            }
        }

        if quiet_ready {
            return std::task::Poll::Ready(false);
        }
        return std::task::Poll::Pending;
    })
    .await
}

#[async_trait::async_trait]
impl bridge_core::ports::ConfigSource for FileConfigSource {
    async fn load(&self) -> Result<RegistrySnapshot, bridge_core::error::BridgeError> {
        let s = tokio::fs::read_to_string(&self.path).await.map_err(|e| {
            bridge_core::error::BridgeError::ConfigInvalid {
                reason: format!("read {}: {e}", self.path.display()),
            }
        })?;
        RegistryConfig::parse(&s)
            .and_then(|c| Self::admit_snapshot(c, self.served_policy))
            .map_err(|e| bridge_core::error::BridgeError::ConfigInvalid {
                reason: e.to_string(),
            })
    }

    fn watch(&self) -> futures::stream::BoxStream<'static, RegistrySnapshot> {
        let path = self.path.clone();
        let frozen = self.served_policy;
        // (a) Watch the PARENT directory, not the file inode — atomic-rename saves
        // replace the inode, which a file-watch would miss after the first event.
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        // The filename we re-load on any relevant directory event.
        let file_name = path.file_name().map(|n| n.to_os_string());

        let (tx, rx) = tokio::sync::mpsc::channel::<RegistrySnapshot>(8);

        // Seed deduplication from the exact startup bytes loaded into the live registry when
        // provided (or fall back to the current on-disk bytes for standalone callers) BEFORE
        // registering the watcher. A post-registration reconciliation read below catches any
        // edit that landed between the startup/seed read and watcher registration.
        let mut last_state: Option<Vec<u8>> = self
            .initial_bytes
            .clone()
            .or_else(|| std::fs::read(&path).ok());

        // notify's callback runs on its own thread; bridge its events to async land
        // over an unbounded channel of "something changed" signals.
        let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let init_tx = raw_tx.clone();
        let filter_name = file_name.clone();
        // Create + REGISTER the watcher SYNCHRONOUSLY, before this function returns.
        // Registering inside the spawned task would race the caller: a `watch()`-then-
        // edit sequence could fire the (single) edit before the watcher is live and miss
        // it forever. Events that land before the loop starts are buffered in `raw_rx`.
        let watcher =
            match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(ev) = res {
                    if is_relevant_config_event(&ev, filter_name.as_deref()) {
                        let _ = raw_tx.send(());
                    }
                }
            }) {
                Ok(w) => Some(w),
                Err(e) => {
                    tracing::warn!(error = %e, "config watcher init failed; watch disabled");
                    None
                }
            };
        let watcher = watcher.and_then(|mut w| {
            use notify::Watcher;
            match w.watch(&parent, notify::RecursiveMode::NonRecursive) {
                Ok(()) => Some(w),
                Err(e) => {
                    tracing::warn!(dir = %parent.display(), error = %e, "config watch failed; watch disabled");
                    None
                }
            }
        });
        // Always enqueue one post-registration reconciliation check through the same 200 ms
        // trailing-edge debounce loop — even if watcher setup failed — then drop `init_tx` so
        // the stream closes cleanly after that attempt when `watcher` is `None`.
        let _ = init_tx.send(());
        drop(init_tx);

        #[cfg(test)]
        let on_failure = self.on_failure.clone();

        tokio::spawn(async move {
            // (c) Keep the watcher alive for the whole task — `notify` stops delivering
            // events the instant it is dropped. `None` = init failed; the loop below reconciles
            // once and then terminates when `raw_rx` returns `None`.
            let _watcher = watcher;

            let mut carry_signal = false;
            loop {
                // Block until at least one change signal arrives (or consume a signal carried
                // across the previous pass's hard debounce cap).
                if !std::mem::take(&mut carry_signal) && raw_rx.recv().await.is_none() {
                    break; // watcher dropped (only happens at task end) → stop.
                }
                // (b) Trailing-edge debounce: wait for 200 ms of quiet (capped at 2 s) so a
                // burst of events or a save straddling the startup window settles before reading.
                carry_signal = wait_quiet_debounce(
                    &mut raw_rx,
                    std::time::Duration::from_millis(200),
                    std::time::Duration::from_secs(2),
                )
                .await;

                // Re-load by PATH (not inode) so we pick up the freshly-renamed file, and skip
                // unchanged bytes (e.g. stale pre-startup FSEvents, rescans, or split events).
                let current_state = tokio::fs::read(&path).await.ok();
                if current_state == last_state {
                    continue;
                }
                last_state = current_state;
                match Self::try_load_policy_bytes(last_state.as_deref(), frozen) {
                    // (d) Keep-last-good: only emit on a successful parse.
                    ReloadSnapshot::Ready(snap) => {
                        if tx.send(snap).await.is_err() {
                            break; // (e) receiver dropped → stop the task.
                        }
                    }
                    ReloadSnapshot::GovernanceRefused => {}
                    ReloadSnapshot::Failed => {
                        tracing::warn!(path = %path.display(), "config reload failed; keeping last-good");
                        #[cfg(test)]
                        if let Some(tx) = &on_failure {
                            let _ = tx.send(());
                        }
                    }
                }
            }

            // (c) `_watcher` lived for the whole task; drop it explicitly here.
            drop(_watcher);
        });

        Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
    }
}

#[cfg(test)]
mod metrics_config_tests {
    use super::*;

    #[test]
    fn review_history_defaults_on_and_allows_explicit_opt_out() {
        let base = "default='x'\n[[agents]]\nid='x'\ncmd='echo'\n[server]\n";
        for custody in [
            "",
            "[custody]",
            "[custody]\nreview_history=true",
            "[custody]\nreview_history=false",
        ] {
            let cfg = RegistryConfig::parse(&format!("{base}\n{custody}")).unwrap();
            assert_eq!(cfg.custody.review_history, !custody.contains("false"));
            assert!(cfg.custody.push);
        }
    }

    #[test]
    fn metrics_defaults_off_with_prometheus_exporter_and_turn_log_true() {
        let cfg = RegistryConfig::parse(
            "default = \"codex\"\n[server]\naddr = \"127.0.0.1:0\"\n[[agents]]\nid = \"codex\"\ncmd = \"codex\"",
        )
        .unwrap();
        let metrics = cfg.metrics_config().unwrap();
        assert!(!metrics.enabled);
        assert!(metrics.prometheus);
        assert!(metrics.turn_log);
    }

    #[test]
    fn metrics_rejects_unknown_exporter() {
        let cfg = RegistryConfig::parse(
            "default = \"codex\"\n[server]\naddr = \"127.0.0.1:0\"\n[metrics]\nenabled = true\nexporters = [\"prometheus\", \"otel\"]\n[[agents]]\nid = \"codex\"\ncmd = \"codex\"",
        )
        .unwrap();
        let err = cfg.metrics_config().unwrap_err().to_string();
        assert!(err.contains("unsupported [metrics].exporters"));
    }
}

#[cfg(test)]
mod traces_config_tests {
    use super::*;

    const BASE: &str = r#"
default = "codex"
[server]
addr = "127.0.0.1:0"
[[agents]]
id = "codex"
cmd = "codex"
"#;

    #[test]
    fn traces_config_defaults_disabled() {
        let cfg = RegistryConfig::parse(BASE).unwrap();
        let traces = cfg.traces_config().unwrap();

        assert!(!traces.enabled);
        assert_eq!(traces.journal_max_bytes, 16_777_216);
        assert_eq!(traces.journal_max_events, 100_000);
        assert_eq!(traces.artifact_max_bytes, 4_194_304);
        assert_eq!(traces.max_task_turns, 512);
    }

    #[test]
    fn traces_config_rejects_zero_limits() {
        for key in [
            "journal_max_bytes",
            "journal_max_events",
            "artifact_max_bytes",
            "max_task_turns",
        ] {
            let raw = format!("{BASE}\n[traces]\nenabled = true\n{key} = 0\n");
            let err = RegistryConfig::parse(&raw)
                .unwrap()
                .traces_config()
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("[traces]") && err.contains(key) && err.contains("> 0"),
                "unexpected error for {key}: {err}"
            );
        }
    }

    #[test]
    fn traces_config_independent_from_metrics() {
        let raw = format!(
            "{BASE}\n[metrics]\nenabled = false\nturn_log = false\n[traces]\nenabled = true\n"
        );
        let cfg = RegistryConfig::parse(&raw).unwrap();
        let metrics = cfg.metrics_config().unwrap();
        let traces = cfg.traces_config().unwrap();

        assert!(!metrics.enabled);
        assert!(!metrics.turn_log);
        assert!(traces.enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_effect_key_path_parses_without_touching_the_file() {
        let raw = "default=\"x\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n\
                   [security]\nprovider_effect_key_file=\"/definitely/not/read/provider-effect.key\"\n\
                   [server]\n";
        let config = RegistryConfig::parse(raw).unwrap();
        assert_eq!(
            config.provider_effect_key_path().unwrap().as_deref(),
            Some(Path::new("/definitely/not/read/provider-effect.key"))
        );
    }

    #[test]
    fn provider_effect_key_path_rejects_relative_or_parent_components_without_io() {
        for path in ["relative.key", "/absolute/../aliased.key"] {
            let raw = format!(
                "default=\"x\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n\
                 [security]\nprovider_effect_key_file=\"{path}\"\n[server]\n"
            );
            let config = RegistryConfig::parse(&raw).unwrap();
            assert!(
                config.provider_effect_key_path().is_err(),
                "accepted {path}"
            );
        }
    }

    #[cfg(unix)]
    fn provider_effect_key_fixture(
        name: &str,
        bytes: &[u8],
    ) -> (tempfile::TempDir, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let canonical_temp = std::fs::canonicalize(temp.path()).unwrap();
        let secret_root = canonical_temp.join("secret-state");
        std::fs::create_dir(&secret_root).unwrap();
        std::fs::set_permissions(&secret_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = secret_root.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        (temp, secret_root, path)
    }

    #[cfg(unix)]
    #[test]
    fn provider_effect_key_loader_accepts_only_the_pinned_owner_private_file() {
        let (_temp, _root, path) = provider_effect_key_fixture("provider.key", &[7_u8; 32]);
        let key = load_provider_effect_key_file(&path, &[], &[]).unwrap();
        assert_eq!(format!("{key:?}"), "ProviderEffectKeyV1([REDACTED])");
        assert_eq!(key.key_id().as_str().len(), 64);
    }

    #[cfg(unix)]
    #[test]
    fn provider_effect_key_loader_rejects_wrong_shape_links_modes_and_aliases() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_short_temp, _short_root, short) =
            provider_effect_key_fixture("short.key", &[1_u8; 31]);
        assert!(load_provider_effect_key_file(&short, &[], &[]).is_err());

        let (_mode_temp, _mode_root, permissive) =
            provider_effect_key_fixture("permissive.key", &[2_u8; 32]);
        std::fs::set_permissions(&permissive, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(load_provider_effect_key_file(&permissive, &[], &[]).is_err());

        let (_link_temp, link_root, target) =
            provider_effect_key_fixture("target.key", &[3_u8; 32]);
        let symlink = link_root.join("symlink.key");
        std::os::unix::fs::symlink(&target, &symlink).unwrap();
        assert!(load_provider_effect_key_file(&symlink, &[], &[]).is_err());
        let hardlink = link_root.join("hardlink.key");
        std::fs::hard_link(&target, &hardlink).unwrap();
        assert!(load_provider_effect_key_file(&target, &[], &[]).is_err());
        assert!(load_provider_effect_key_file(&hardlink, &[], &[]).is_err());

        let (_forbidden_temp, forbidden_root, forbidden) =
            provider_effect_key_fixture("forbidden.key", &[4_u8; 32]);
        assert!(load_provider_effect_key_file(
            &forbidden,
            std::slice::from_ref(&forbidden_root),
            &[]
        )
        .is_err());
        assert!(
            load_provider_effect_key_file(&forbidden, &[], std::slice::from_ref(&forbidden))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn provider_effect_key_loader_rejects_repository_custody() {
        let (_temp, root, path) = provider_effect_key_fixture("repo.key", &[5_u8; 32]);
        std::fs::create_dir(root.join(".git")).unwrap();
        assert!(load_provider_effect_key_file(&path, &[], &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn provider_effect_key_creator_is_no_clobber_complete_and_owner_private() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let temp = tempfile::tempdir().unwrap();
        let canonical_temp = std::fs::canonicalize(temp.path()).unwrap();
        let root = canonical_temp.join("secret-state");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.join("provider.key");

        create_provider_effect_key_file(&path).unwrap();
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.len(), 32);
        assert_eq!(metadata.nlink(), 1);
        assert_eq!(metadata.mode() & 0o777, 0o600);
        let first = std::fs::read(&path).unwrap();
        assert!(load_provider_effect_key_file(&path, &[], &[]).is_ok());

        assert!(create_provider_effect_key_file(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), first);

        let target = root.join("target");
        std::fs::write(&target, b"unchanged").unwrap();
        let link = root.join("link.key");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(create_provider_effect_key_file(&link).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"unchanged");
    }

    fn vc(runtime: Option<&str>) -> VerifyConfig {
        VerifyConfig {
            runtime: runtime.map(str::to_string),
            image: "img".into(),
            cache: "c".into(),
            egress: bridge_core::domain::EgressPolicy::Open,
        }
    }

    #[test]
    fn gate_rejects_defaulted_runtime_when_only_podman_allowed() {
        let out = gate_verify_runtime(Some(Ok(vc(None))), &["podman".to_string()]);
        let err = out.unwrap().unwrap_err();
        assert!(
            format!("{err:?}").contains("docker"),
            "rejection names the resolved default 'docker'"
        );
    }

    #[test]
    fn gate_rejects_explicit_disallowed_runtime() {
        let out = gate_verify_runtime(Some(Ok(vc(Some("docker")))), &["podman".to_string()]);
        assert!(out.unwrap().is_err());
    }

    #[test]
    fn gate_allows_explicit_allowed_runtime() {
        let out = gate_verify_runtime(Some(Ok(vc(Some("podman")))), &["podman".to_string()]);
        assert_eq!(out.unwrap().unwrap().runtime.as_deref(), Some("podman"));
    }

    #[test]
    fn gate_back_compat_defaulted_docker_allowed_and_normalized() {
        let out = gate_verify_runtime(
            Some(Ok(vc(None))),
            &["docker".to_string(), "codex-acp".to_string()],
        );
        // Existing docker configs unaffected, AND the defaulted runtime is normalized to an explicit value
        // so no downstream consumer re-defaults (review MAJOR 4).
        assert_eq!(out.unwrap().unwrap().runtime.as_deref(), Some("docker"));
    }

    #[test]
    fn gate_preserves_prior_error() {
        let prior = Err(ConfigError::Registry("prior config error".into()));
        let out = gate_verify_runtime(Some(prior), &["podman".to_string()]);
        assert!(
            matches!(out, Some(Err(ConfigError::Registry(m))) if m.contains("prior config error"))
        );
    }

    #[test]
    fn gate_passes_through_none() {
        assert!(gate_verify_runtime(None, &["podman".to_string()]).is_none());
    }

    #[test]
    fn delegation_parsed_with_env_expansion() {
        std::env::set_var("PEER_TOKEN_T10", "sek");
        let c = RegistryConfig::parse(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\nargs=[]\n[server]\n\
             [delegation]\npeer_url=\"http://p\"\nauth=\"bearer:${PEER_TOKEN_T10}\"\n",
        )
        .unwrap();
        let d = c.delegation.unwrap();
        assert_eq!(d.peer_url, "http://p");
        assert_eq!(d.auth, "bearer:sek");
    }

    #[test]
    fn config_without_delegation_still_valid() {
        let c = RegistryConfig::parse(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\nargs=[]\n[server]\n",
        )
        .unwrap();
        assert!(c.delegation.is_none());
        assert_eq!(c.server.addr, "127.0.0.1:8080");
    }

    #[test]
    fn missing_env_var_errors() {
        let r = RegistryConfig::parse(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\nargs=[]\n[server]\n\
             [delegation]\npeer_url=\"http://p\"\nauth=\"bearer:${DEFINITELY_UNSET_VAR_XYZ}\"\n",
        );
        assert!(matches!(r, Err(ConfigError::MissingEnvVar(_))));
    }

    // -----------------------------------------------------------------------
    // RegistryConfig / RegistrySnapshot tests (Task 7 / Increment 3b)
    // -----------------------------------------------------------------------

    #[test]
    fn parses_agents_and_default() {
        let toml = r#"
default = "codex"

[registry]
allowed_cmds = ["codex-acp", "kiro-cli"]

[[agents]]
id = "codex"
cmd = "codex-acp"
model = "gpt-5.5"
effort = "high"
mode = "read-only"
preflight = true
fallback_models = ["gpt-5.4", "gpt-5.3"]

[[agents]]
id = "kiro"
cmd = "kiro-cli"
args = ["acp"]

[server]
addr = "127.0.0.1:8080"
"#;
        let snap = RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap();
        assert_eq!(snap.default.as_str(), "codex");
        assert_eq!(snap.entries.len(), 2);
        assert!(snap.allowed_cmds.contains(&"kiro-cli".to_string()));
        let codex = snap
            .entries
            .iter()
            .find(|e| e.id.as_str() == "codex")
            .unwrap();
        assert_eq!(codex.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(codex.effort, Some(bridge_core::domain::Effort::High));
        assert!(codex.preflight);
        assert_eq!(
            codex.fallback_models,
            vec!["gpt-5.4".to_string(), "gpt-5.3".to_string()]
        );
        let kiro = snap
            .entries
            .iter()
            .find(|e| e.id.as_str() == "kiro")
            .unwrap();
        assert_eq!(kiro.args, vec!["acp".to_string()]);
    }

    #[test]
    fn allowed_cmds_defaults_to_entry_cmds_when_absent() {
        // A TOML with NO [registry] section → allowed_cmds defaults to the set of entry cmds.
        let toml = r#"
default = "alpha"

[[agents]]
id = "alpha"
cmd = "alpha-cli"

[[agents]]
id = "beta"
cmd = "beta-cli"

[server]
"#;
        let snap = RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap();
        // Both cmds should be in allowed_cmds (sorted + deduped).
        assert!(snap.allowed_cmds.contains(&"alpha-cli".to_string()));
        assert!(snap.allowed_cmds.contains(&"beta-cli".to_string()));
        assert_eq!(snap.allowed_cmds.len(), 2);
    }

    #[test]
    fn fallback_models_reject_empty_or_trimmed_ids() {
        let err = RegistryConfig::parse(
            r#"default="codex"
[[agents]]
id="codex"
cmd="codex-acp"
preflight=true
fallback_models=["good", " bad"]
[server]
addr="127.0.0.1:8080"
"#,
        )
        .unwrap()
        .into_snapshot()
        .unwrap_err();
        assert!(err.to_string().contains("fallback_models"));
    }

    const PROVIDER_CHAINS: &str = r#"
default = "source"
[[agents]]
id = "source"
cmd = "codex-acp"
model = "model-a"
[[agents]]
id = "target"
cmd = "codex-acp"
model = "model-b"
[[agents]]
id = "third"
cmd = "codex-acp"
model = "model-c"
[[routing.chains]]
id = "capacity"
source = { agent = "source", model = "model-a" }
causes = ["quota_exhausted", "rate_limited"]
steps = [{ agent = "target", model = "model-b" }]
[[billing_identities]]
agent = "source"
model = "model-a"
account_group = "platform"
billing_mode = "metered"
[server]
"#;

    #[test]
    fn billing_provider_uses_exact_operator_mapping_and_freezes_config() {
        let mut config = RegistryConfig::parse(PROVIDER_CHAINS).unwrap();
        let provider = config.billing_provider_v1().unwrap();
        config.billing_identities[0].account_group = "changed".into();
        config.billing_identities[0].billing_mode =
            bridge_core::routing::BillingModeV1::Subscription;
        let original = provider.identity("source", Some("model-a")).unwrap();
        assert_eq!(original.account_group, "platform");
        assert_eq!(original.billing_mode, "metered");
        let next = config
            .billing_provider_v1()
            .unwrap()
            .identity("source", Some("model-a"))
            .unwrap();
        assert_eq!(next.account_group, "changed");
        assert_eq!(next.billing_mode, "subscription");
        for (agent, model) in [
            ("target", Some("model-a")),
            ("source", Some("unknown")),
            ("source", None),
        ] {
            assert!(provider.identity(agent, model).is_none());
        }
        config.billing_identities[0].agent = "missing".into();
        assert!(config.billing_provider_v1().is_err());
    }

    #[tokio::test]
    async fn serve_billing_reload_freezes_rows_and_rejects_invalid_generations() {
        use bridge_core::{
            accounting::*, ids::AttemptIdentity, ports::ConfigSource,
            translator::AccountingSelectionV1,
        };
        use bridge_store::sqlite::SqliteStore;
        use std::sync::Arc;
        for registry_backed in [false, true] {
            for invalid in [None, Some("mapping"), Some("registry")] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(&path, PROVIDER_CHAINS).unwrap();
                let source = FileConfigSource::new(&path);
                let initial = source.load().await.unwrap();
                let initial_identities = initial.billing_identities.clone();
                let registry = Arc::new(
                    bridge_registry::registry::Registry::new(
                        initial,
                        Arc::new(|_| panic!("billing must not probe providers")),
                    )
                    .unwrap(),
                );
                let billing = Arc::new(if registry_backed {
                    BillingProviderV1::from_registry(Arc::clone(&registry))
                } else {
                    BillingProviderV1::new(initial_identities)
                });
                assert_eq!(billing.accepts_registry_snapshot(), registry_backed);
                let store_path = dir.path().join("tasks.sqlite");
                let store = Arc::new(SqliteStore::open_shared_history(&store_path).unwrap());
                let accounting = AccountingV1 {
                    billing: Some(billing.clone()),
                    ..AccountingV1::new(store.clone())
                };
                let owner = AttemptIdentity::initial().unwrap();
                let attribution = UsageAttributionV1 {
                    agent: "source".into(),
                    effective_model: Some("model-a".into()),
                    ..Default::default()
                };
                let old = AccountingSelectionV1::new(owner.clone(), attribution.clone())
                    .unwrap()
                    .start(&accounting)
                    .await
                    .unwrap();
                let old_attribution = old.attribution().clone();
                assert_eq!(
                    old_attribution.billing.as_ref().unwrap().account_group,
                    "platform"
                );
                // Change the spawn-frozen credential policy and billing mapping in one file generation.
                let mut changed = PROVIDER_CHAINS
                    .replace("account_group = \"platform\"", "account_group = \"B\"")
                    .replacen(
                        "cmd = \"codex-acp\"",
                        "cmd = \"codex-acp\"\nauth_method = \"credential-B\"",
                        1,
                    );
                match invalid {
                    Some("mapping") => {
                        changed = changed.replace("agent = \"source\"", "agent = \"missing\"")
                    }
                    Some("registry") => {
                        changed = changed.replace("default = \"source\"", "default = \"missing\"")
                    }
                    _ => {}
                }
                std::fs::write(&path, changed).unwrap();
                // This is the same loader and apply pair used by serve's watch/reconcile loop.
                if let Some(snapshot) = FileConfigSource::try_load(&path).await {
                    assert_eq!(
                        billing.apply(registry.as_ref(), snapshot).await.is_err(),
                        invalid.is_some()
                    );
                } else {
                    assert_eq!(invalid, Some("mapping"));
                }
                let next = AccountingSelectionV1::new(owner, attribution)
                    .unwrap()
                    .start(&accounting)
                    .await
                    .unwrap();
                let next_attribution = next.attribution().clone();
                let group = &next_attribution.billing.as_ref().unwrap().account_group;
                assert_eq!(group, if invalid.is_none() { "B" } else { "platform" });
                assert_eq!(old.attribution(), &old_attribution);
                old.into_attempt().preparation_failed().await.unwrap();
                next.into_attempt().preparation_failed().await.unwrap();
                let entry = bridge_core::ports::AgentRegistry::entry_snapshot(
                    registry.as_ref(),
                    &AgentId::parse("source").unwrap(),
                )
                .unwrap();
                assert_eq!(
                    entry.auth_method.as_deref(),
                    invalid.is_none().then_some("credential-B")
                );
                drop(accounting);
                drop(store);
                let conn = rusqlite::Connection::open_with_flags(
                    dir.path().join("tasks.sqlite.usage-v1.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                let rows: Vec<UsageAttemptV1> = conn
                    .prepare("SELECT record_json FROM usage_attempts_v1")
                    .unwrap()
                    .query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .map(|r| serde_json::from_str(&r.unwrap()).unwrap())
                    .collect();
                assert_eq!(rows.len(), 2);
                for expected in [old_attribution, next_attribution] {
                    let row = rows
                        .iter()
                        .find(|r| r.attribution.turn == expected.turn)
                        .unwrap();
                    assert_eq!(row.attribution, expected);
                    assert!(row.finalized);
                }
            }
        }
    }

    #[test]
    fn provider_governance_requires_explicit_safe_chains_and_billing_identities() {
        let config = RegistryConfig::parse(PROVIDER_CHAINS).unwrap();
        let identities = config.billing_identities_v1().unwrap();
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].account_group, "platform");
        let chains = config.fallback_chains_v1().unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].steps.len(), 1);
        assert_eq!(chains[0].causes.len(), 2);
        config.into_snapshot().unwrap();

        for invalid in [
            PROVIDER_CHAINS.replace("agent = \"target\"", "agent = \"missing\""),
            PROVIDER_CHAINS.replace("model = \"model-b\" }", "model = \"unknown\" }"),
            PROVIDER_CHAINS.replace("steps = [{ agent = \"target\", model = \"model-b\" }]", "steps = []"),
            PROVIDER_CHAINS.replace("causes = [\"quota_exhausted\", \"rate_limited\"]", "causes = []"),
            PROVIDER_CHAINS.replace("steps = [{ agent = \"target\", model = \"model-b\" }]", "steps = [{ agent = \"source\", model = \"model-a\" }]"),
            PROVIDER_CHAINS.replace("steps = [{ agent = \"target\", model = \"model-b\" }]", "steps = [{ agent = \"target\", model = \"model-b\" }, { agent = \"target\", model = \"model-b\" }]"),
            PROVIDER_CHAINS.replace("[[billing_identities]]", "[[billing_identities]]\nagent = \"source\"\nmodel = \"model-a\"\naccount_group = \"other\"\nbilling_mode = \"subscription\"\n[[billing_identities]]"),
        ] {
            assert!(RegistryConfig::parse(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn provider_chains_freeze_order_and_keep_disjoint_source_causes_separate() {
        use bridge_core::diagnostics::DiagnosticFailureClass as Class;
        use bridge_core::routing::{
            decide_fallback, select_fallback_chain, ExclusionEvidenceV1, FallbackPositionV1,
            ReplayEvidenceV1, RoutingDecisionV1,
        };
        let evidence = ReplayEvidenceV1 {
            prompt_acceptance: ExclusionEvidenceV1::Excluded,
            effects: ExclusionEvidenceV1::Excluded,
            cleanup_completed: true,
        };
        let source = AgentId::parse("source").unwrap();
        let config = RegistryConfig::parse(PROVIDER_CHAINS).unwrap();
        let chains = config.fallback_chains_v1().unwrap();
        let chain = select_fallback_chain(&chains, &source, "model-a", Class::RateLimited).unwrap();
        assert!(
            matches!(decide_fallback(Some(chain), Class::RateLimited, evidence, FallbackPositionV1::Source), RoutingDecisionV1::Next(next) if next.agent.as_str() == "target")
        );
        assert_eq!(
            decide_fallback(
                Some(chain),
                Class::RateLimited,
                evidence,
                FallbackPositionV1::Step(0)
            ),
            RoutingDecisionV1::Exhausted
        );

        let separate = PROVIDER_CHAINS.replace(
            "[[billing_identities]]",
            r#"
[[routing.chains]]
id = "billing"
source = { agent = "source", model = "model-a" }
causes = ["billing_failure"]
steps = [{ agent = "third", model = "model-c" }]
[[billing_identities]]"#,
        );
        let chains = RegistryConfig::parse(&separate)
            .unwrap()
            .fallback_chains_v1()
            .unwrap();
        assert_eq!(chains.len(), 2);
        let chain =
            select_fallback_chain(&chains, &source, "model-a", Class::QuotaExhausted).unwrap();
        assert!(
            matches!(decide_fallback(Some(chain), Class::QuotaExhausted, evidence, FallbackPositionV1::Source), RoutingDecisionV1::Next(next) if next.agent.as_str() == "target")
        );
        assert_eq!(
            decide_fallback(
                Some(chain),
                Class::BillingFailure,
                evidence,
                FallbackPositionV1::Step(0)
            ),
            RoutingDecisionV1::OriginalFailure
        );
        let overlap = separate.replace(
            "causes = [\"billing_failure\"]",
            "causes = [\"quota_exhausted\"]",
        );
        assert!(RegistryConfig::parse(&overlap)
            .unwrap_err()
            .to_string()
            .contains("overlapping"));

        let ordered = PROVIDER_CHAINS.replace("steps = [{ agent = \"target\", model = \"model-b\" }]", "steps = [{ agent = \"target\", model = \"model-b\" }, { agent = \"third\", model = \"model-c\" }]");
        let chains = RegistryConfig::parse(&ordered)
            .unwrap()
            .fallback_chains_v1()
            .unwrap();
        let chain = &chains[0];
        for (position, agent) in [
            (FallbackPositionV1::Source, "target"),
            (FallbackPositionV1::Step(0), "third"),
        ] {
            assert!(
                matches!(decide_fallback(Some(chain), Class::QuotaExhausted, evidence, position), RoutingDecisionV1::Next(next) if next.agent.as_str() == agent)
            );
        }
        assert_eq!(
            decide_fallback(
                Some(chain),
                Class::QuotaExhausted,
                evidence,
                FallbackPositionV1::Step(1)
            ),
            RoutingDecisionV1::Exhausted
        );
    }

    #[test]
    fn provider_chains_reject_cycles_across_declarations() {
        let cyclic = PROVIDER_CHAINS.replace(
            "[[billing_identities]]",
            r#"
[[routing.chains]]
id = "back"
source = { agent = "target", model = "model-b" }
causes = ["billing_failure"]
steps = [{ agent = "source", model = "model-a" }]
[[billing_identities]]"#,
        );
        assert!(RegistryConfig::parse(&cyclic)
            .unwrap_err()
            .to_string()
            .contains("cycle"));
    }

    #[test]
    fn provider_posture_refuses_unrepresented_authority() {
        let mut config = RegistryConfig::parse(PROVIDER_CHAINS).unwrap();
        config.agents[1]
            .extensions
            .insert("tools".into(), toml::Value::Boolean(true));
        assert!(config.fallback_chains_v1().is_err());
        config.agents[1].extensions.clear();
        config.agents[1]
            .skills
            .push(skills::SkillDeclaration::default());
        assert!(config.fallback_chains_v1().is_err());
    }

    #[test]
    fn provider_posture_normalizes_runtime_and_refuses_argument_authority_change() {
        let read_only = PROVIDER_CHAINS.replace(
            "id = \"source\"",
            "id = \"source\"\nargs = [\"--sandbox=read-only\"]",
        );
        assert!(RegistryConfig::parse(&read_only)
            .unwrap_err()
            .to_string()
            .contains("posture"));
        let sandbox = r#"
[agents.sandbox]
image = "reader:fixed"
mount = "/repo"
access = "ro"
egress = "open"
"#;
        let mut config = RegistryConfig::parse(PROVIDER_CHAINS).unwrap();
        for (index, agent) in config.agents.iter_mut().enumerate() {
            agent.sandbox = Some(
                toml::from_str(sandbox.trim().strip_prefix("[agents.sandbox]").unwrap()).unwrap(),
            );
            if index == 1 {
                agent.sandbox.as_mut().unwrap().runtime = Some("docker".into());
            }
        }
        let chains = config.fallback_chains_v1().unwrap();
        assert_eq!(chains[0].source.posture, chains[0].steps[0].posture);
        config.agents[1].sandbox.as_mut().unwrap().runtime = Some("podman".into());
        assert!(config
            .fallback_chains_v1()
            .unwrap_err()
            .to_string()
            .contains("posture"));
    }

    #[test]
    fn provider_posture_compares_mcp_as_a_set_and_refuses_narrower_authority() {
        let mut config = RegistryConfig::parse(PROVIDER_CHAINS).unwrap();
        let mcp: McpToml = toml::from_str(
            r#"
name = "tools"
command = "/tools/server"
args = ["{cwd}"]
[[env]]
name = "FIRST"
value = "public"
[[env]]
name = "SECOND"
value_from_env = "GC1_TEST_REFERENCE"
"#,
        )
        .unwrap();
        // Compare declaration authority without resolving a live credential.
        // Use literals here because admission validates referenced env availability.
        let mut mcp = mcp;
        mcp.env[1].value_from_env = None;
        mcp.env[1].value = Some("second".into());
        config.agents[0].mcp = vec![mcp.clone()];
        mcp.env.reverse();
        config.agents[1].mcp = vec![mcp];
        let chains = config.fallback_chains_v1().unwrap();
        assert_eq!(chains[0].source.posture, chains[0].steps[0].posture);
        config.agents[1].mcp.clear();
        assert!(config
            .fallback_chains_v1()
            .unwrap_err()
            .to_string()
            .contains("posture"));
    }

    #[test]
    fn effort_parses_all_levels_and_rejects_invalid() {
        // All valid levels round-trip.
        for (s, expected) in [
            ("minimal", bridge_core::domain::Effort::Minimal),
            ("low", bridge_core::domain::Effort::Low),
            ("medium", bridge_core::domain::Effort::Medium),
            ("high", bridge_core::domain::Effort::High),
            ("xhigh", bridge_core::domain::Effort::Xhigh),
            ("max", bridge_core::domain::Effort::Max),
        ] {
            assert_eq!(parse_effort(s).unwrap(), expected, "failed for {s:?}");
        }
        // Invalid value → Err(ConfigError::Registry).
        let err = parse_effort("bogus").unwrap_err();
        assert!(
            matches!(err, ConfigError::Registry(_)),
            "expected Registry variant, got: {err:?}"
        );
    }

    #[test]
    fn pre_authenticated_rejects_explicit_auth_method() {
        let toml = r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"
auth_method = "chat-gpt"
pre_authenticated = true

[server]
"#;

        let parsed = RegistryConfig::parse(toml).expect("pre_authenticated is valid syntax");
        let err = parsed.into_snapshot().unwrap_err();
        assert!(
            err.to_string().contains("pre_authenticated")
                && err.to_string().contains("auth_method"),
            "contradictory auth policy should name both settings: {err}"
        );
    }

    #[test]
    fn pre_authenticated_flows_into_agent_entry() {
        let toml = r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"
pre_authenticated = true

[server]
"#;

        let snapshot = RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap();
        assert!(snapshot.entries[0].pre_authenticated);
        assert!(snapshot.entries[0].auth_method.is_none());
    }

    #[test]
    fn pre_authenticated_rejects_api_agent() {
        let toml = r#"
default = "api"

[[agents]]
id = "api"
kind = "api"
base_url = "http://localhost:11434/v1"
pre_authenticated = true

[server]
"#;

        let err = RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap_err();
        assert!(
            err.to_string().contains("pre_authenticated")
                && err.to_string().contains("ACP process agents"),
            "invalid API auth policy should be explicit: {err}"
        );
    }

    #[test]
    fn host_fallback_eligibility_defaults_false_and_accepts_only_unsandboxed_acp() {
        let default_snapshot = RegistryConfig::parse(
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]
"#,
        )
        .unwrap()
        .into_snapshot()
        .unwrap();
        assert!(!default_snapshot.entries[0].host_fallback_eligible);

        let eligible_snapshot = RegistryConfig::parse(
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"
host_fallback_eligible = true

[server]
"#,
        )
        .unwrap()
        .into_snapshot()
        .unwrap();
        assert!(eligible_snapshot.entries[0].host_fallback_eligible);
    }

    #[test]
    fn host_fallback_eligibility_rejects_non_host_read_only_targets() {
        let invalid = [
            (
                "api",
                r#"
default = "target"

[[agents]]
id = "target"
kind = "api"
base_url = "http://localhost:11434/v1"
host_fallback_eligible = true

[server]
"#,
            ),
            (
                "sandboxed acp",
                r#"
default = "target"
allowed_cwd_root = "/repo"

[[agents]]
id = "target"
cmd = "codex-acp"
host_fallback_eligible = true

[agents.sandbox]
image = "reader:latest"
mount = "/repo"
access = "ro"
egress = "open"

[server]
"#,
            ),
            (
                "container_rw",
                r#"
default = "target"
allowed_cwd_root = "/repo"

[[agents]]
id = "target"
kind = "container_rw"
cmd = "codex-acp"
host_fallback_eligible = true

[agents.sandbox]
image = "writer:latest"
mount = "/repo"
access = "rw"
egress = "open"

[server]
"#,
            ),
        ];

        for (case, toml) in invalid {
            let error = RegistryConfig::parse(toml)
                .unwrap()
                .into_snapshot()
                .unwrap_err();
            assert!(
                error.to_string().contains("host_fallback_eligible"),
                "{case} rejection should name the invalid capability: {error}"
            );
        }
    }

    #[test]
    fn rename_new_sessions_defaults_false_and_accepts_codex_acp_on_host_and_in_containers() {
        let default_snapshot = RegistryConfig::parse(
            r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]
"#,
        )
        .unwrap()
        .into_snapshot()
        .unwrap();
        assert!(!default_snapshot.entries[0].rename_new_sessions);

        let accepted = [
            (
                "host, bare cmd",
                r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"
rename_new_sessions = true

[server]
"#,
            ),
            (
                "host, cmd given as a path",
                r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "/usr/local/bin/codex-acp"
rename_new_sessions = true

[server]
"#,
            ),
            (
                "read-only container",
                r#"
default = "codex"
allowed_cwd_root = "/repo"

[[agents]]
id = "codex"
cmd = "codex-acp"
rename_new_sessions = true

[agents.sandbox]
image = "reader:latest"
mount = "/repo"
access = "ro"
egress = "open"

[server]
"#,
            ),
            (
                "container_rw",
                r#"
default = "codex"
allowed_cwd_root = "/repo"

[[agents]]
id = "codex"
kind = "container_rw"
cmd = "codex-acp"
rename_new_sessions = true

[agents.sandbox]
image = "writer:latest"
mount = "/repo"
access = "rw"
egress = "open"

[server]
"#,
            ),
        ];
        for (case, toml) in accepted {
            let snapshot = RegistryConfig::parse(toml)
                .unwrap()
                .into_snapshot()
                .unwrap_or_else(|error| panic!("{case} must be accepted: {error}"));
            assert!(snapshot.entries[0].rename_new_sessions, "{case}");
        }
    }

    #[test]
    fn rename_new_sessions_rejects_every_cmd_but_codex_acp() {
        let invalid = [
            (
                "another adapter",
                r#"
default = "target"

[[agents]]
id = "target"
cmd = "claude-agent-acp"
rename_new_sessions = true

[server]
"#,
            ),
            (
                "a wrapper under another file name",
                r#"
default = "target"

[[agents]]
id = "target"
cmd = "/opt/wrappers/codex-acp-wrapper"
rename_new_sessions = true

[server]
"#,
            ),
            (
                "another adapter in a container",
                r#"
default = "target"
allowed_cwd_root = "/repo"

[[agents]]
id = "target"
kind = "container_rw"
cmd = "claude-agent-acp"
rename_new_sessions = true

[agents.sandbox]
image = "writer:latest"
mount = "/repo"
access = "rw"
egress = "open"

[server]
"#,
            ),
            (
                "an api agent, which has no cmd",
                r#"
default = "target"

[[agents]]
id = "target"
kind = "api"
base_url = "http://localhost:11434/v1"
rename_new_sessions = true

[server]
"#,
            ),
        ];

        for (case, toml) in invalid {
            let error = RegistryConfig::parse(toml)
                .unwrap()
                .into_snapshot()
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("\"target\"") && error.contains("rename_new_sessions"),
                "{case} rejection should name the agent and the field: {error}"
            );
        }

        // The same entries are valid once the option is left off.
        for (case, toml) in invalid {
            RegistryConfig::parse(&toml.replace("rename_new_sessions = true\n", ""))
                .unwrap()
                .into_snapshot()
                .unwrap_or_else(|error| panic!("{case} without the option: {error}"));
        }
    }

    // -----------------------------------------------------------------------
    // FileConfigSource tests (Task 8 / Increment 3b)
    // -----------------------------------------------------------------------

    const V1_STRING: &str = r#"default="codex"
[registry]
allowed_cmds=["codex-acp"]
[[agents]]
id="codex"
cmd="codex-acp"
[server]
addr="127.0.0.1:8080"
"#;

    // A self-consistent v2: default="kiro", one agent id="kiro"/cmd="kiro-cli",
    // allowed_cmds=["kiro-cli"].
    const V2_STRING: &str = r#"default="kiro"
[registry]
allowed_cmds=["kiro-cli"]
[[agents]]
id="kiro"
cmd="kiro-cli"
args=["acp"]
[server]
addr="127.0.0.1:8080"
"#;

    #[tokio::test]
    async fn load_parses_via_into_snapshot() {
        use bridge_core::ports::ConfigSource;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        std::fs::write(&path, V1_STRING).unwrap();
        let src = FileConfigSource::new(path.clone());
        let snap = src.load().await.unwrap();
        assert_eq!(snap.default.as_str(), "codex");
        assert_eq!(snap.entries.len(), 1);
    }

    #[tokio::test]
    async fn load_errors_on_missing_file() {
        use bridge_core::ports::ConfigSource;
        let dir = tempfile::tempdir().unwrap();
        let src = FileConfigSource::new(dir.path().join("does-not-exist.toml"));
        let err = src.load().await.unwrap_err();
        assert!(
            matches!(err, bridge_core::error::BridgeError::ConfigInvalid { .. }),
            "expected ConfigInvalid, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn watch_emits_on_edit_via_atomic_rename() {
        use bridge_core::ports::ConfigSource;
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        std::fs::write(&path, V1_STRING).unwrap();

        let src = FileConfigSource::new(path.clone());
        // load() returns v1.
        assert_eq!(src.load().await.unwrap().default.as_str(), "codex");

        // Start watching, then ATOMICALLY RENAME a v2 over the file (editor-style
        // save → new inode — the footgun a file-inode watch silently misses).
        let mut stream = src.watch();
        let tmp = dir.path().join(".a2a-bridge.toml.tmp");
        std::fs::write(&tmp, V2_STRING).unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        // A snapshot with default "kiro" must arrive within the timeout. The window
        // is generous (200ms debounce + fs-event latency) to stay non-flaky.
        let snap = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("watch must emit within 5s")
            .expect("stream not ended");
        assert_eq!(snap.default.as_str(), "kiro");
    }

    #[tokio::test]
    async fn watch_keeps_last_good_on_parse_error() {
        use bridge_core::ports::ConfigSource;
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        std::fs::write(&path, V1_STRING).unwrap();

        let src = FileConfigSource::new(path.clone());
        let mut stream = src.watch();

        // First write GARBAGE (parse fails) — must NOT emit, must NOT tear down.
        let tmp = dir.path().join(".garbage.tmp");
        std::fs::write(&tmp, "this is not valid toml = = =").unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        // Then write a valid v2 — the stream survives and emits the good snapshot.
        let tmp2 = dir.path().join(".v2.tmp");
        std::fs::write(&tmp2, V2_STRING).unwrap();
        std::fs::rename(&tmp2, &path).unwrap();

        let snap = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("watch must still emit after a transient parse error")
            .expect("stream not ended");
        assert_eq!(snap.default.as_str(), "kiro");
    }

    #[test]
    fn config_event_filter_keeps_rescan_write_and_permission_metadata_and_drops_read_noise() {
        use std::ffi::OsStr;
        use std::path::PathBuf;

        let target = Some(OsStr::new("config.toml"));

        let rescan = notify::Event::new(notify::EventKind::Other)
            .add_path(PathBuf::from("/tmp/some-parent-dir"))
            .set_flag(notify::event::Flag::Rescan);
        assert!(
            is_relevant_config_event(&rescan, target),
            "Flag::Rescan with parent dir must never be dropped"
        );

        // Permission/ownership metadata and Linux IN_CLOSE_WRITE must be kept.
        for kept in [
            notify::Event::new(notify::EventKind::Modify(
                notify::event::ModifyKind::Metadata(notify::event::MetadataKind::Any),
            )),
            notify::Event::new(notify::EventKind::Modify(
                notify::event::ModifyKind::Metadata(notify::event::MetadataKind::Ownership),
            )),
            notify::Event::new(notify::EventKind::Modify(
                notify::event::ModifyKind::Metadata(notify::event::MetadataKind::Permissions),
            )),
            notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write,
            ))),
            notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::To,
            ))),
        ] {
            let ev = kept.add_path(PathBuf::from("/tmp/some-parent-dir/config.toml"));
            assert!(
                is_relevant_config_event(&ev, target),
                "expected event to be kept: {ev:?}"
            );
        }

        // Read/open access and non-permission metadata noise must be dropped.
        for dropped in [
            notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Open(
                notify::event::AccessMode::Read,
            ))),
            notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Read)),
            notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Read,
            ))),
            notify::Event::new(notify::EventKind::Modify(
                notify::event::ModifyKind::Metadata(notify::event::MetadataKind::Extended),
            )),
            notify::Event::new(notify::EventKind::Modify(
                notify::event::ModifyKind::Metadata(notify::event::MetadataKind::AccessTime),
            )),
        ] {
            let ev = dropped.add_path(PathBuf::from("/tmp/some-parent-dir/config.toml"));
            assert!(
                !is_relevant_config_event(&ev, target),
                "expected noise event to be dropped: {ev:?}"
            );
        }

        let unrelated = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Data(notify::event::DataChange::Content),
        ))
        .add_path(PathBuf::from("/tmp/some-parent-dir/.config.toml.tmp.1"));
        assert!(!is_relevant_config_event(&unrelated, target));
    }

    #[tokio::test]
    async fn watch_reconciles_edit_made_between_startup_read_and_watch_start() {
        use bridge_core::ports::ConfigSource;
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        // Disk already holds V2 while startup registry was built from V1.
        std::fs::write(&path, V2_STRING).unwrap();

        let src = FileConfigSource::with_initial_bytes(path, V1_STRING.as_bytes().to_vec());
        let mut stream = src.watch();

        let snap = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("watch must reconcile startup-to-watch edit without a second write")
            .expect("stream not ended");
        assert_eq!(snap.default.as_str(), "kiro");
    }

    #[tokio::test]
    async fn watch_reconciles_rapid_post_start_edits_to_final_snapshot() {
        use bridge_core::ports::ConfigSource;
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        std::fs::write(&path, V1_STRING).unwrap();

        let src = FileConfigSource::with_initial_bytes(path.clone(), V1_STRING.as_bytes().to_vec());
        let mut stream = src.watch();

        // Perform two rapid atomic renames after watch starts. Under OS event-delivery variance
        // (e.g. macOS FSEvents latency under load), the watcher may coalesce both into V2 or emit
        // the valid intermediate snapshot before V2; either way it must reconcile to V2 with no
        // spurious trailing reloads. Timing assertions for trailing-edge debounce live in the
        // deterministic paused-clock `wait_quiet_debounce_*` unit tests below.
        let intermediate = "default = \"mid\"\n[[agents]]\nid = \"mid\"\ncmd = \"echo\"\n";
        let tmp_mid = dir.path().join(".mid.tmp");
        std::fs::write(&tmp_mid, intermediate).unwrap();
        std::fs::rename(&tmp_mid, &path).unwrap();

        let tmp_v2 = dir.path().join(".v2.tmp");
        std::fs::write(&tmp_v2, V2_STRING).unwrap();
        std::fs::rename(&tmp_v2, &path).unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_final = false;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let snap = tokio::time::timeout(remaining, stream.next())
                .await
                .expect("watcher must reconcile rapid post-start edits to final V2 snapshot")
                .expect("stream not ended");
            if snap.default.as_str() == "kiro" {
                saw_final = true;
                break;
            }
            assert_eq!(
                snap.default.as_str(),
                "mid",
                "unexpected intermediate snapshot before V2"
            );
        }
        assert!(saw_final, "watcher must reach final V2 snapshot");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(400), stream.next())
                .await
                .is_err(),
            "no spurious reload should fire after V2 settles"
        );
    }

    #[tokio::test]
    async fn watch_deduplicates_unchanged_rewrite_and_reloads_after_invalid_revert() {
        use bridge_core::ports::ConfigSource;
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        std::fs::write(&path, V1_STRING).unwrap();

        let (fail_tx, mut fail_rx) = tokio::sync::mpsc::unbounded_channel();
        let src = FileConfigSource::with_initial_bytes(path.clone(), V1_STRING.as_bytes().to_vec())
            .with_failure_signal(fail_tx);
        let mut stream = src.watch();

        // Rewriting identical V1 bytes must NOT emit a duplicate reload.
        let tmp = dir.path().join(".same.tmp");
        std::fs::write(&tmp, V1_STRING).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), stream.next())
                .await
                .is_err(),
            "unchanged rewrite must be deduplicated"
        );

        // Transition V1 -> invalid -> V1: wait for the watcher's failure signal before reverting
        // so we prove the intermediate invalid state was actually observed.
        let tmp_bad = dir.path().join(".bad.tmp");
        std::fs::write(&tmp_bad, "broken = = =").unwrap();
        std::fs::rename(&tmp_bad, &path).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), fail_rx.recv())
            .await
            .expect("watcher must observe invalid config before revert")
            .expect("failure channel open");

        let tmp_v1 = dir.path().join(".v1.tmp");
        std::fs::write(&tmp_v1, V1_STRING).unwrap();
        std::fs::rename(&tmp_v1, &path).unwrap();
        let snap = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("reverting to V1 after invalid content must re-emit")
            .expect("stream not ended");
        assert_eq!(snap.default.as_str(), "codex");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watch_recovers_after_permission_restore_without_content_rewrite() {
        use bridge_core::ports::ConfigSource;
        use futures::StreamExt;
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            // Root bypasses mode 000 read refusal; skip gracefully in root containers.
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a-bridge.toml");
        std::fs::write(&path, V1_STRING).unwrap();

        let (fail_tx, mut fail_rx) = tokio::sync::mpsc::unbounded_channel();
        let src = FileConfigSource::with_initial_bytes(path.clone(), V1_STRING.as_bytes().to_vec())
            .with_failure_signal(fail_tx);
        let mut stream = src.watch();

        // Atomically install V2 with mode 000 (unreadable), wait deterministically until the
        // watcher observes the read failure (setting last_state = None), then chmod 0644 only.
        let tmp = dir.path().join(".unreadable.tmp");
        std::fs::write(&tmp, V2_STRING).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), fail_rx.recv())
            .await
            .expect("watcher must observe unreadable mode-000 config before chmod recovery")
            .expect("failure channel open");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let snap = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("permission restore (chmod 0644) must trigger reload without a second write")
            .expect("stream not ended");
        assert_eq!(snap.default.as_str(), "kiro");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_quiet_debounce_extends_on_timeout_boundary_event_and_honors_cap() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let debounce = std::time::Duration::from_millis(200);
        let max_wait = std::time::Duration::from_millis(500);

        // 1) Startup-straddling burst: events at 150 ms and 240 ms extend the 200 ms quiet
        //    window to 440 ms rather than firing at 200 ms.
        let started0 = tokio::time::Instant::now();
        let mut fut0 = Box::pin(wait_quiet_debounce(&mut rx, debounce, max_wait));
        assert!(futures::poll!(&mut fut0).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(150)).await;
        tx.send(()).unwrap();
        assert!(futures::poll!(&mut fut0).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(90)).await;
        tx.send(()).unwrap();
        assert!(futures::poll!(&mut fut0).is_pending());
        (&mut fut0).await;
        drop(fut0);
        assert_eq!(
            started0.elapsed(),
            std::time::Duration::from_millis(440),
            "trailing-edge debounce must settle 200 ms after the last event at 240 ms"
        );

        // 2) Exact quiet-timeout boundary: advance to t = 200 ms and queue an event BEFORE
        //    polling `fut`. With `biased;` polling `quiet_sleep` before `raw_rx.recv()`, this
        //    exercises the quiet-timeout boundary branch and extends the window to 400 ms.
        let started1 = tokio::time::Instant::now();
        let mut fut1 = Box::pin(wait_quiet_debounce(&mut rx, debounce, max_wait));
        assert!(futures::poll!(&mut fut1).is_pending());
        tokio::time::advance(debounce).await;
        tx.send(()).unwrap();
        assert!(
            futures::poll!(&mut fut1).is_pending(),
            "boundary event at quiet timeout must extend quiet window instead of finishing"
        );
        (&mut fut1).await;
        drop(fut1);
        assert_eq!(
            started1.elapsed(),
            std::time::Duration::from_millis(400),
            "boundary event must extend quiet window by a full 200 ms"
        );

        // 3) Hard-cap precedence with events queued at expiry: keep extending up to `max_wait`,
        //    then advance to exact `max_wait` and queue two events BEFORE polling. Start half a
        //    millisecond into a timer tick so `max_sleep` (rounded up to the next 1 ms tick by
        //    Tokio) is still Pending at exact `max_deadline`: the direct clock check must still
        //    complete immediately at exact `max_wait` and leave BOTH queued events untouched in
        //    `rx` for the next pass.
        tokio::time::advance(std::time::Duration::from_micros(500)).await;
        let started2 = tokio::time::Instant::now();
        let mut fut2 = Box::pin(wait_quiet_debounce(&mut rx, debounce, max_wait));
        assert!(futures::poll!(&mut fut2).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(150)).await;
        tx.send(()).unwrap();
        assert!(futures::poll!(&mut fut2).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(150)).await;
        tx.send(()).unwrap();
        assert!(futures::poll!(&mut fut2).is_pending());
        // Clock is at +300 ms (halfway into a tick), quiet deadline is clamped to max_wait (+500 ms).
        // Advance to exact +500 ms (before Tokio's next 1 ms timer tick) and queue two events.
        tokio::time::advance(std::time::Duration::from_millis(200)).await;
        tx.send(()).unwrap();
        tx.send(()).unwrap();
        assert!(
            futures::poll!(&mut fut2).is_ready(),
            "hard max_wait cap must complete at exact max_deadline even before Tokio's next 1 ms tick"
        );
        drop(fut2);
        assert_eq!(started2.elapsed(), max_wait);
        assert!(
            rx.try_recv().is_ok() && rx.try_recv().is_ok() && rx.try_recv().is_err(),
            "both events queued at the hard cap must remain available for the next pass"
        );
        // Re-align the paused clock onto an exact 1 ms tick boundary for the next subtest.
        tokio::time::advance(std::time::Duration::from_micros(500)).await;

        // 4) Exhausted Tokio task coop budget at the quiet boundary: drain a dummy channel in
        //    the same poll until Tokio's budget hits zero, then poll `wait_quiet_debounce` at
        //    t = 200 ms with a queued signal. It must still observe the signal and extend to 400 ms.
        let started3 = tokio::time::Instant::now();
        let mut fut3 = Box::pin(wait_quiet_debounce(&mut rx, debounce, max_wait));
        assert!(futures::poll!(&mut fut3).is_pending());
        tokio::time::advance(debounce).await;
        tx.send(()).unwrap();
        let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..256 {
            dtx.send(()).unwrap();
        }
        let pending_under_zero_budget = std::future::poll_fn(|cx| {
            use std::future::Future;
            let mut drained = 0usize;
            while drx.poll_recv(cx).is_ready() {
                drained += 1;
            }
            assert!(
                drained > 0 && drained < 256,
                "coop budget must be exhausted before polling wait_quiet_debounce"
            );
            std::task::Poll::Ready(fut3.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(
            pending_under_zero_budget,
            "exhausted coop budget at quiet boundary must not bypass quiet-window extension"
        );
        let carried3 = (&mut fut3).await;
        drop(fut3);
        assert!(!carried3);
        assert_eq!(
            started3.elapsed(),
            std::time::Duration::from_millis(400),
            "quiet-boundary extension under exhausted budget must still settle at 400 ms"
        );

        // 5) Mid-poll deschedule crossing `max_deadline`:
        //    (a) Clock crosses cap between top-of-loop check and pre-recv recheck -> stops
        //        before consuming the signal (`carry = false`, signal stays in `rx`).
        let base_a = tokio::time::Instant::now();
        let mut step_a = 0usize;
        let clock_a = move || {
            let t = match step_a {
                0 => base_a,
                1 => base_a + std::time::Duration::from_millis(499),
                _ => base_a + max_wait,
            };
            step_a += 1;
            t
        };
        tx.send(()).unwrap();
        let mut fut_a = Box::pin(wait_quiet_debounce_with_clock(
            &mut rx, debounce, max_wait, clock_a,
        ));
        assert_eq!(
            futures::poll!(&mut fut_a),
            std::task::Poll::Ready(false),
            "crossing cap before pre-recv recheck must stop without consuming signal"
        );
        drop(fut_a);
        assert!(
            rx.try_recv().is_ok() && rx.try_recv().is_err(),
            "signal must remain in rx when cap is caught by pre-recv recheck"
        );

        //    (b) Clock crosses cap during `poll_recv` itself -> consumes signal and returns
        //        `carry = true` so `watch()` runs a follow-up pass without losing the signal.
        let base_b = tokio::time::Instant::now();
        let mut step_b = 0usize;
        let clock_b = move || {
            let t = match step_b {
                0 => base_b,
                1 | 2 => base_b + std::time::Duration::from_millis(499),
                _ => base_b + max_wait,
            };
            step_b += 1;
            t
        };
        tx.send(()).unwrap();
        let mut fut_b = Box::pin(wait_quiet_debounce_with_clock(
            &mut rx, debounce, max_wait, clock_b,
        ));
        assert_eq!(
            futures::poll!(&mut fut_b),
            std::task::Poll::Ready(true),
            "consuming a signal as the clock crosses max_deadline must return carry = true"
        );
        drop(fut_b);
        assert!(rx.try_recv().is_err());
    }

    // -----------------------------------------------------------------------
    // Task 13: kind parse + warm-pool extension getters
    // -----------------------------------------------------------------------

    #[test]
    fn kind_parses_and_defaults_to_acp() {
        let snap = RegistryConfig::parse(
            "default=\"c\"\n[[agents]]\nid=\"c\"\ncmd=\"codex-acp\"\nkind=\"acp\"\n\
             [[agents]]\nid=\"k\"\ncmd=\"kiro-cli\"\n[server]\n",
        )
        .unwrap()
        .into_snapshot()
        .unwrap();
        let c = snap.entries.iter().find(|e| e.id.as_str() == "c").unwrap();
        let k = snap.entries.iter().find(|e| e.id.as_str() == "k").unwrap();
        assert_eq!(c.kind, bridge_core::domain::AgentKind::Acp); // explicit
        assert_eq!(k.kind, bridge_core::domain::AgentKind::Acp); // default
    }

    #[test]
    fn invalid_kind_is_config_error() {
        let r = RegistryConfig::parse(
            "default=\"c\"\n[[agents]]\nid=\"c\"\ncmd=\"claude\"\nkind=\"nope\"\n[server]\n",
        )
        .unwrap()
        .into_snapshot();
        assert!(r.is_err());
    }

    // -----------------------------------------------------------------------
    // Task 15: surface-A ripple — kind="api", cmd optional, base_url
    // -----------------------------------------------------------------------

    #[test]
    fn parse_kind_accepts_api() {
        assert_eq!(
            parse_kind("api").unwrap(),
            bridge_core::domain::AgentKind::Api
        );
        assert!(parse_kind("bogus").is_err());
    }

    // --- B1 [sandbox] parse layer (S0 / S2 / EgressPolicy conversion) ----------

    const SB_OK: &str = "default=\"a\"\nallowed_cwd_root=\"/work\"\n[[agents]]\nid=\"a\"\ncmd=\"claude-agent-acp\"\n[agents.sandbox]\nimage=\"img\"\nmount=\"/work\"\naccess=\"ro\"\negress=\"open\"\n[server]\n";

    #[test]
    fn sandbox_mount_must_equal_allowed_cwd_root() {
        assert!(RegistryConfig::parse(SB_OK)
            .unwrap()
            .into_snapshot()
            .is_ok());
        let bad = SB_OK.replace("mount=\"/work\"", "mount=\"/work/sub\"");
        assert!(
            RegistryConfig::parse(&bad)
                .unwrap()
                .into_snapshot()
                .is_err(),
            "mount != allowed_cwd_root must reject"
        );
    }

    #[test]
    fn sandbox_default_allowed_cmds_uses_runtime_not_cli() {
        // No [registry] → allowed_cmds defaults; a sandboxed agent must NOT self-reject (default docker).
        let snap = RegistryConfig::parse(SB_OK)
            .unwrap()
            .into_snapshot()
            .unwrap();
        assert!(snap.allowed_cmds.contains(&"docker".to_string()));
        assert!(!snap.allowed_cmds.contains(&"claude-agent-acp".to_string()));
    }

    #[test]
    fn sandbox_egress_locked_requires_network_and_proxy() {
        let bad = SB_OK.replace("egress=\"open\"", "egress=\"locked\"");
        assert!(
            RegistryConfig::parse(&bad)
                .unwrap()
                .into_snapshot()
                .is_err(),
            "locked without network/proxy must reject at the EgressPolicy conversion"
        );
    }

    #[test]
    fn sandbox_requires_allowed_cwd_root() {
        // S2: a sandboxed entry with NO allowed_cwd_root must fail into_snapshot.
        let bad = SB_OK.replace("allowed_cwd_root=\"/work\"\n", "");
        assert!(RegistryConfig::parse(&bad)
            .unwrap()
            .into_snapshot()
            .is_err());
    }

    #[test]
    fn watchdog_toml_parses_per_agent() {
        let toml = r#"
            default = "c"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "c"
            cmd = "codex-acp"
            [agents.watchdog]
            idle_timeout_secs = 30
            hard_wall_clock_secs = 600
            [[agents]]
            id = "plain"
            cmd = "codex-acp"
        "#;
        let snap = RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap();
        let wd = snap
            .entries
            .iter()
            .find(|e| e.id.as_str() == "c")
            .unwrap()
            .watchdog
            .as_ref()
            .unwrap();
        assert_eq!(wd.idle_timeout, std::time::Duration::from_secs(30));
        assert_eq!(wd.hard_wall_clock, std::time::Duration::from_secs(600));
        assert!(
            snap.entries
                .iter()
                .find(|e| e.id.as_str() == "plain")
                .unwrap()
                .watchdog
                .is_none(),
            "agents without [agents.watchdog] must leave watchdog disabled"
        );

        let bad = toml.replace("idle_timeout_secs = 30", "idle_timeout_secs = 0");
        assert!(
            RegistryConfig::parse(&bad)
                .unwrap()
                .into_snapshot()
                .is_err(),
            "idle_timeout_secs = 0 must be rejected"
        );
        let bad = toml.replace("hard_wall_clock_secs = 600", "hard_wall_clock_secs = 0");
        assert!(
            RegistryConfig::parse(&bad)
                .unwrap()
                .into_snapshot()
                .is_err(),
            "hard_wall_clock_secs = 0 must be rejected"
        );
        // > 30 days is rejected (an unbounded value would overflow Instant+Duration).
        let bad = toml.replace(
            "hard_wall_clock_secs = 600",
            "hard_wall_clock_secs = 9999999999",
        );
        assert!(
            RegistryConfig::parse(&bad)
                .unwrap()
                .into_snapshot()
                .is_err(),
            "an absurd hard_wall_clock_secs must be rejected (overflow guard)"
        );
    }

    #[test]
    fn agent_liveness_toml_parses_through_the_shared_parser() {
        use bridge_core::domain::AgentLivenessConfig;
        use bridge_core::turn_liveness::LivenessOverrideV1;

        let toml = r#"
            default = "c"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "c"
            cmd = "codex-acp"
            [agents.liveness]
            silence_cutoff_secs = 1200
            work_cutoff_secs = 0
            [[agents]]
            id = "plain"
            cmd = "codex-acp"
        "#;
        let liveness = |toml: &str, agent: &str| {
            RegistryConfig::parse(toml)
                .unwrap()
                .into_snapshot()
                .map(|snap| {
                    snap.entries
                        .iter()
                        .find(|e| e.id.as_str() == agent)
                        .unwrap()
                        .liveness
                })
        };
        assert_eq!(
            liveness(toml, "c").unwrap(),
            Some(AgentLivenessConfig {
                silence_cutoff: Some(LivenessOverrideV1::Ms(1_200_000)),
                work_cutoff: Some(LivenessOverrideV1::Off),
            }),
            "0 is off, N is whole seconds"
        );
        assert_eq!(
            liveness(toml, "plain").unwrap(),
            None,
            "agents without [agents.liveness] inherit the built-in bounds"
        );

        let one_field = toml.replace("work_cutoff_secs = 0\n", "");
        assert_eq!(
            liveness(&one_field, "c").unwrap(),
            Some(AgentLivenessConfig {
                silence_cutoff: Some(LivenessOverrideV1::Ms(1_200_000)),
                work_cutoff: None,
            }),
            "an absent field inherits"
        );
        let empty = one_field.replace("silence_cutoff_secs = 1200\n", "");
        assert_eq!(
            liveness(&empty, "c").unwrap(),
            None,
            "an empty table changes nothing, its provider-effect digest included"
        );

        // The 30-day maximum is the watchdog's; one second more is refused.
        let thirty_days = toml.replace(
            "silence_cutoff_secs = 1200",
            "silence_cutoff_secs = 2592000",
        );
        assert_eq!(
            liveness(&thirty_days, "c").unwrap().unwrap().silence_cutoff,
            Some(LivenessOverrideV1::Ms(2_592_000_000))
        );
        // TOML integers stop at i64::MAX; the parser's own u64::MAX case is in bridge-core.
        for too_long in ["2592001", "9223372036854775807"] {
            let bad = toml.replace(
                "work_cutoff_secs = 0",
                &format!("work_cutoff_secs = {too_long}"),
            );
            let Err(error) = liveness(&bad, "c") else {
                panic!("work_cutoff_secs = {too_long} must be refused");
            };
            assert!(
                error.to_string().contains("liveness work_cutoff_secs"),
                "{error}"
            );
        }
        let typo = toml.replace("work_cutoff_secs", "work_cutoff");
        assert!(
            RegistryConfig::parse(&typo).is_err(),
            "an unknown [agents.liveness] key must be rejected"
        );
        let negative = toml.replace("silence_cutoff_secs = 1200", "silence_cutoff_secs = -1");
        assert!(RegistryConfig::parse(&negative).is_err());
    }

    #[test]
    fn top_level_watchdog_table_is_rejected() {
        // The watchdog is PER-AGENT; a top-level [watchdog] would be a silent no-op -> reject it.
        let toml = r#"
            default = "c"
            [server]
            addr = "127.0.0.1:8080"
            [watchdog]
            idle_timeout_secs = 30
            hard_wall_clock_secs = 600
            [[agents]]
            id = "c"
            cmd = "codex-acp"
        "#;
        assert!(
            RegistryConfig::parse(toml)
                .unwrap()
                .into_snapshot()
                .is_err(),
            "a top-level [watchdog] table must be rejected (use [agents.watchdog])"
        );
    }

    #[test]
    fn verify_config_parses_structured_commands_and_locked_egress() {
        let c = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [verify]
            image = "a2a-toolchain:latest"
            cache = "a2a-verify-cache"
            egress = "locked"
            network = "a2a-verify-egress"
            proxy = "http://a2a-verify-proxy:8888"
            [[languages]]
            id = "rust"
            fetch = "cargo fetch --locked"
            warm_cache = "a2a-impl-lsp-cache"
            dep_cache_path = "/cargo"
            verify_cache_path = "/cache"
            [[languages.verify]]
            name = "fmt"
            cmd = "cargo fmt --all -- --check"
            [[languages.verify]]
            name = "test"
            cmd = "cargo test --locked"
            gate = false
            "#,
        )
        .unwrap();
        let v = c.verify.as_ref().unwrap().to_config().unwrap();
        assert_eq!(v.image, "a2a-toolchain:latest");
        assert_eq!(v.cache, "a2a-verify-cache");
        assert!(matches!(
            v.egress,
            bridge_core::domain::EgressPolicy::Locked { .. }
        ));
        let profiles = c.language_profiles().unwrap();
        assert_eq!(profiles.len(), 1);
        let commands = &profiles[0].verify_commands;
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].name, "fmt");
        assert!(commands[0].gate); // gate defaults to true
        assert!(!commands[1].gate); // explicit gate=false
    }

    #[test]
    fn verify_config_rejects_locked_without_network() {
        let c = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [verify]
            image = "i"
            cache = "c"
            egress = "locked"
            proxy = "http://p:8888"
            "#,
        )
        .unwrap();
        let e = c.verify.as_ref().unwrap().to_config().unwrap_err();
        assert!(format!("{e:?}").contains("requires network"));
    }

    #[test]
    fn legacy_verify_commands_is_rejected() {
        let e = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [verify]
            image = "i"
            cache = "c"
            egress = "open"
            [[verify.commands]]
            name = "t"
            cmd = "cargo test"
            "#,
        )
        .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("verify.commands"));
        assert!(msg.contains("languages"));
    }

    #[test]
    fn profile_needs_at_least_one_verify_command() {
        let c = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [[languages]]
            id = "rust"
            fetch = "cargo fetch --locked"
            warm_cache = "a2a-impl-lsp-cache"
            dep_cache_path = "/cargo"
            verify_cache_path = "/cache"
            "#,
        )
        .unwrap();
        let e = c.language_profiles().unwrap_err();
        assert!(e.to_string().contains("at least one"));
    }

    // ---- F-1 item 3: warm_cache/[verify].cache alias rejection --------------------------------
    //
    // `warm_cache` and `[verify].cache` both feed `verify::cache_volume_name(base, repo_canon)`. An
    // aliased base collapses the LOCKED verify volume (F-1 item 1 names/labels its containers; the S5
    // lock serializes them) and the warm-deps volume (F-1 item 2's NEW lock) onto the SAME Docker volume
    // name for a repo — but the two paths take DIFFERENT lock namespaces (`verify-`/`warm-`, F-1 item 2)
    // that never mutually exclude each other, so a concurrent verify + warm-deps fetch could still
    // corrupt the shared volume.
    //
    // Review fix: this lives in `RegistryConfig::parse` (not `language_profiles`, which only
    // `select_profile`'s implement/run-workflow path and `validate --config`'s `ValidationScope::Full`
    // ever reach) so EVERY caller of `parse` — including `serve`/`mcp`'s own boot preflight, which
    // validates at `ValidationScope::Startup` and never calls `language_profiles` at all — rejects the
    // alias at the earliest common point. `startup_validation_still_catches_a_warm_cache_verify_cache_alias`
    // in bin main.rs's test module proves the operator-visible path (serve/mcp boot) this was missing.

    #[test]
    fn parse_rejects_a_warm_cache_that_aliases_verify_cache() {
        let e = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [verify]
            image = "i"
            cache = "shared-cache"
            egress = "open"
            [[languages]]
            id = "rust"
            fetch = "cargo fetch --locked"
            warm_cache = "shared-cache"
            dep_cache_path = "/cargo"
            verify_cache_path = "/cache"
            [[languages.verify]]
            name = "t"
            cmd = "cargo test"
            "#,
        )
        .unwrap_err();
        let msg = e.to_string();
        // Names BOTH keys + the offending value + the offending language, so an operator can find and
        // fix the exact two lines without guessing.
        assert!(msg.contains("warm_cache"), "{msg}");
        assert!(msg.contains("[verify].cache"), "{msg}");
        assert!(msg.contains("shared-cache"), "{msg}");
        assert!(msg.contains("rust"), "{msg}");
    }

    #[test]
    fn parse_rejects_aliasing_in_a_non_first_language() {
        // Guards against an implementation that only checks the FIRST [[languages]] entry.
        let e = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [verify]
            image = "i"
            cache = "shared-cache"
            egress = "open"
            [[languages]]
            id = "go"
            fetch = "go mod download"
            warm_cache = "go-warm-cache"
            dep_cache_path = "/gomodcache"
            verify_cache_path = "/gobuildcache"
            [[languages.verify]]
            name = "t"
            cmd = "go test ./..."
            [[languages]]
            id = "rust"
            fetch = "cargo fetch --locked"
            warm_cache = "shared-cache"
            dep_cache_path = "/cargo"
            verify_cache_path = "/cache"
            [[languages.verify]]
            name = "t"
            cmd = "cargo test"
            "#,
        )
        .unwrap_err();
        assert!(e.to_string().contains("rust"), "{e}");
    }

    #[test]
    fn language_profiles_accepts_distinct_warm_cache_and_verify_cache_bases() {
        let c = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [verify]
            image = "i"
            cache = "a2a-verify-cache"
            egress = "open"
            [[languages]]
            id = "rust"
            fetch = "cargo fetch --locked"
            warm_cache = "a2a-impl-lsp-cache"
            dep_cache_path = "/cargo"
            verify_cache_path = "/cache"
            [[languages.verify]]
            name = "t"
            cmd = "cargo test"
            "#,
        )
        .unwrap();
        assert!(c.language_profiles().is_ok());
    }

    #[test]
    fn language_profiles_allows_any_warm_cache_when_no_verify_block_is_configured() {
        // No [verify] block at all: nothing to alias against.
        let c = RegistryConfig::parse(
            r#"
            default = "x"
            [server]
            addr = "127.0.0.1:8080"
            [[agents]]
            id = "x"
            cmd = "echo"
            [[languages]]
            id = "rust"
            fetch = "cargo fetch --locked"
            warm_cache = "any-cache"
            dep_cache_path = "/cargo"
            verify_cache_path = "/cache"
            [[languages.verify]]
            name = "t"
            cmd = "cargo test"
            "#,
        )
        .unwrap();
        assert!(c.language_profiles().is_ok());
    }

    #[test]
    fn tracked_example_configs_use_distinct_warm_cache_and_verify_cache_bases() {
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
            include_str!("../../../examples/a2a-bridge.slicing-implement.toml"),
        ] {
            let profiles = RegistryConfig::parse(raw).unwrap().language_profiles();
            assert!(profiles.is_ok(), "{raw:?}: {:?}", profiles.err());
        }
    }

    #[test]
    fn tracked_example_write_agents_keep_loopback_off_the_egress_proxy() {
        // A `:rw` implementor runs the project's tests in its own container. Without NO_PROXY for
        // loopback, tests that talk to a local mock server go through the egress proxy and fail.
        for (name, raw) in [
            (
                "containerized",
                include_str!("../../../examples/a2a-bridge.containerized.toml"),
            ),
            (
                "containerized.podman",
                include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
            ),
            (
                "r2f1b-impl",
                include_str!("../../../examples/a2a-bridge.r2f1b-impl.toml"),
            ),
            (
                "slicing-implement",
                include_str!("../../../examples/a2a-bridge.slicing-implement.toml"),
            ),
            (
                "tiers",
                include_str!("../../../examples/a2a-bridge.tiers.toml"),
            ),
        ] {
            let config = RegistryConfig::parse(raw).unwrap();
            let mut write_agents = 0;
            for agent in &config.agents {
                let Some(sandbox) = agent.sandbox.as_ref() else {
                    continue;
                };
                if sandbox.access != "rw" || sandbox.egress != "locked" {
                    continue;
                }
                write_agents += 1;
                let no_proxy = sandbox.no_proxy.as_deref().unwrap_or_default();
                let hosts: Vec<&str> = no_proxy.split(',').map(str::trim).collect();
                for host in ["localhost", "127.0.0.1", "::1"] {
                    assert!(
                        hosts.contains(&host),
                        "{name}: agent {:?} no_proxy {no_proxy:?} lacks {host}",
                        agent.id
                    );
                }
            }
            assert!(write_agents > 0, "{name}: no locked `:rw` agent to check");
        }
    }

    #[test]
    fn tracked_example_language_verify_commands_round_trip() {
        // Pin the FULL (name, cmd, gate) per config — not just names — so a changed test flag, a dropped
        // `--exclude`/`--skip`, or clippy re-added to slicing is caught (gpt-5.5 review MINOR).
        let fmt = ("fmt", "cargo fmt --all -- --check", true);
        let clippy = (
            "clippy",
            "cargo clippy --all-targets --all-features --locked -- -D warnings",
            true,
        );
        let build = ("build", "cargo build --locked", true);
        let bridge_test = (
            "test",
            "cargo nextest run --workspace --locked --no-fail-fast --exclude bridge-container -- --skip process::tests::terminate_reaps_child_no_zombie --skip process::tests::term_ignoring_loop_forces_group_sigkill --skip process::tests::drop_group_kills_descendants",
            true,
        );
        // nextest does not run doctests, so the bridge examples keep them as a separate step.
        let bridge_doctest = (
            "doctest",
            "cargo test --workspace --locked --doc --exclude bridge-container",
            true,
        );
        let slicing_test = ("test", "cargo test --locked --no-fail-fast", true);
        let cases = [
            (
                include_str!("../../../examples/a2a-bridge.containerized.toml"),
                vec![fmt, clippy, build, bridge_test, bridge_doctest],
            ),
            (
                include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
                vec![fmt, clippy, build, bridge_test, bridge_doctest],
            ),
            (
                include_str!("../../../examples/a2a-bridge.slicing-implement.toml"),
                vec![fmt, build, slicing_test],
            ),
        ];
        for (raw, expected) in cases {
            let profiles = RegistryConfig::parse(raw)
                .unwrap()
                .language_profiles()
                .unwrap();
            let rust = profiles.iter().find(|p| p.id == "rust").unwrap();
            let got: Vec<(&str, &str, bool)> = rust
                .verify_commands
                .iter()
                .map(|c| (c.name.as_str(), c.cmd.as_str(), c.gate))
                .collect();
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn tracked_container_profiles_give_the_writer_offline_dependency_access() {
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
        ] {
            let profiles = RegistryConfig::parse(raw)
                .unwrap()
                .language_profiles()
                .unwrap();
            let binding = |id: &str| {
                profiles
                    .iter()
                    .find(|profile| profile.id == id)
                    .unwrap()
                    .cache_binding(bridge_core::profile::CacheCtx::Writer, "warm", "")
            };

            let rust = binding("rust");
            assert!(rust.env.contains(&("CARGO_HOME".into(), "/cargo".into())));
            assert!(rust
                .env
                .contains(&("CARGO_NET_OFFLINE".into(), "true".into())));
            assert_eq!(rust.mounts, vec!["warm:/cargo:ro"]);

            let go = binding("go");
            assert!(go
                .env
                .contains(&("GOMODCACHE".into(), "/go/pkg/mod".into())));
            assert!(go.env.contains(&("GOFLAGS".into(), "-mod=readonly".into())));

            let python = binding("python");
            assert!(python
                .env
                .contains(&("UV_PROJECT_ENVIRONMENT".into(), "/pyvenv".into())));
            assert!(python.env.contains(&("UV_OFFLINE".into(), "true".into())));

            let typescript = binding("typescript");
            assert!(typescript
                .env
                .contains(&("NODE_PATH".into(), "/node_modules".into())));
            assert!(typescript
                .env
                .contains(&("npm_config_offline".into(), "true".into())));
        }
    }

    #[test]
    fn tracked_container_profiles_disable_incremental_compilation_for_one_shot_verify() {
        // R2f1b S1 review repair: the hardcoded bridge_core::profile::rust_profile() is test-only — no
        // production caller reaches it. Production verify profiles come exclusively from TOML
        // (select_profile -> RegistryConfig::language_profiles -> LanguageToml::to_profile), which maps
        // verify_env with NO injected defaults. So CARGO_INCREMENTAL=0 must be set directly in every
        // tracked config's rust [[languages]] verify_env, or no production verify container ever receives
        // it and the AGENTS.md convention documents nothing real.
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
            include_str!("../../../examples/a2a-bridge.slicing-implement.toml"),
        ] {
            let profiles = RegistryConfig::parse(raw)
                .unwrap()
                .language_profiles()
                .unwrap();
            let rust = profiles
                .iter()
                .find(|p| p.id == "rust")
                .expect("rust profile present");
            let verify_env = rust
                .cache_binding(bridge_core::profile::CacheCtx::Verify, "", "")
                .env;
            assert!(
                verify_env.contains(&("CARGO_INCREMENTAL".to_string(), "0".to_string())),
                "tracked config's rust verify_env must force CARGO_INCREMENTAL=0: {verify_env:?}"
            );
        }
    }

    #[test]
    fn example_containerized_go_language_profile() {
        // Check both configs symmetrically — the go profile must be identical in each.
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
        ] {
            let cfg = RegistryConfig::parse(raw).unwrap();
            let profiles = cfg.language_profiles().unwrap();
            let go = profiles
                .iter()
                .find(|p| p.id == "go")
                .expect("go profile present in containerized config");
            // Pin full (name, cmd, gate) tuples — same standard as tracked_example_language_verify_commands_round_trip.
            let got: Vec<(&str, &str, bool)> = go
                .verify_commands
                .iter()
                .map(|c| (c.name.as_str(), c.cmd.as_str(), c.gate))
                .collect();
            assert_eq!(
                got,
                vec![
                    ("gofmt", "test -z \"$(gofmt -l .)\"", true),
                    ("vet", "go vet ./...", true),
                    ("build", "go build ./...", true),
                    ("test", "go test ./...", true),
                ]
            );
        }
    }

    #[test]
    fn example_containerized_python_language_profile() {
        // Check both configs symmetrically — the python profile must be identical in each (guards Docker/
        // Podman drift + the load-bearing uv/pyvenv command strings; the live gate validated them in-container).
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
        ] {
            let cfg = RegistryConfig::parse(raw).unwrap();
            let profiles = cfg.language_profiles().unwrap();
            let py = profiles
                .iter()
                .find(|p| p.id == "python")
                .expect("python profile present in containerized config");
            // Python's "dep cache" is the venv at /pyvenv; fetch ALWAYS creates it then best-effort installs
            // deps (uv sync honors UV_PROJECT_ENVIRONMENT; the requirements fallback honors VIRTUAL_ENV).
            assert!(
                py.fetch_cmd.contains("uv venv /pyvenv")
                    && py
                        .fetch_cmd
                        .contains("UV_PROJECT_ENVIRONMENT=/pyvenv uv sync --frozen")
                    && py
                        .fetch_cmd
                        .contains("VIRTUAL_ENV=/pyvenv uv pip install -r requirements.txt"),
                "python fetch must always-create /pyvenv + dual-path deps: {}",
                py.fetch_cmd
            );
            // The #1d keystone: basedpyright's interpreter override reaches the LSP via the Lsp cache binding.
            let lsp_env = py
                .cache_binding(bridge_core::profile::CacheCtx::Lsp, "", "")
                .env;
            assert!(
                lsp_env
                    .iter()
                    .any(|(k, v)| k == "LSP_MCP_PYTHON_PATH" && v == "/pyvenv/bin/python"),
                "python lsp_env must point basedpyright at the venv interpreter: {lsp_env:?}"
            );
            // Pin full (name, cmd, gate) verify tuples — same standard as the go profile test.
            let got: Vec<(&str, &str, bool)> = py
                .verify_commands
                .iter()
                .map(|c| (c.name.as_str(), c.cmd.as_str(), c.gate))
                .collect();
            assert_eq!(
                got,
                vec![
                    ("format", "ruff format --check .", true),
                    ("lint", "ruff check .", true),
                    (
                        "test",
                        "uv venv --clear /cache/venv && { UV_PROJECT_ENVIRONMENT=/cache/venv uv sync --frozen || VIRTUAL_ENV=/cache/venv uv pip install -r requirements.txt; } && /cache/venv/bin/python -m pytest -q",
                        true
                    ),
                ]
            );
            // #182: persistent /cache/venv must be recreated idempotently across verify runs.
            let test_cmd = py
                .verify_commands
                .iter()
                .find(|c| c.name == "test")
                .expect("python test verify step");
            assert!(
                test_cmd.cmd.contains("uv venv --clear /cache/venv"),
                "python verify test must pass --clear so repeated runs reuse /cache cleanly: {}",
                test_cmd.cmd
            );
        }
        // Also enforce #182 on the r2f1b-impl example config.
        let r2f1b_cfg =
            RegistryConfig::parse(include_str!("../../../examples/a2a-bridge.r2f1b-impl.toml"))
                .unwrap();
        let r2f1b_py = r2f1b_cfg
            .language_profiles()
            .unwrap()
            .into_iter()
            .find(|p| p.id == "python")
            .expect("python profile in r2f1b-impl");
        let r2f1b_test = r2f1b_py
            .verify_commands
            .iter()
            .find(|c| c.name == "test")
            .expect("python test step in r2f1b-impl");
        assert!(r2f1b_test.cmd.contains("uv venv --clear /cache/venv"));
    }

    #[test]
    fn example_containerized_typescript_language_profile() {
        // Check both configs symmetrically — the typescript profile must be identical in each (guards Docker/
        // Podman drift + the load-bearing npm/tsc command strings; validated by the Task 3 live gate).
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
        ] {
            let cfg = RegistryConfig::parse(raw).unwrap();
            let profiles = cfg.language_profiles().unwrap();
            let ts = profiles
                .iter()
                .find(|p| p.id == "typescript")
                .expect("typescript profile present in containerized config");
            // Fetch: copy manifests to / then `cd /` + `npm ci` (installs into /node_modules root-walk
            // target, spiked). The fetch command copies the manifests into / so `npm ci` runs at / and
            // populates the mounted /node_modules volume.
            assert!(
                ts.fetch_cmd.contains("cp /work/package.json /")
                    && ts.fetch_cmd.contains("cp /work/package-lock.json /")
                    && ts.fetch_cmd.contains("npm ci --ignore-scripts"),
                "typescript fetch must copy manifests (separately/tolerant) to / then npm ci --ignore-scripts: {}",
                ts.fetch_cmd
            );
            // lsp_env is empty for TS (swappable via LSP_MCP_TS_SERVER in lsp_env; default unset → tsls).
            let lsp_env = ts
                .cache_binding(bridge_core::profile::CacheCtx::Lsp, "", "")
                .env;
            assert!(
                lsp_env.is_empty(),
                "typescript lsp_env must be empty (swap via lsp_env override, not a default): {lsp_env:?}"
            );
            // Pin full (name, cmd, gate) verify tuples.
            let got: Vec<(&str, &str, bool)> = ts
                .verify_commands
                .iter()
                .map(|c| (c.name.as_str(), c.cmd.as_str(), c.gate))
                .collect();
            assert_eq!(
                got,
                vec![
                    (
                        "typecheck",
                        "cp package.json / 2>/dev/null; cp package-lock.json / 2>/dev/null; (cd / && { npm ci --ignore-scripts || npm install --ignore-scripts || true; }); tsc --noEmit",
                        true
                    ),
                    (
                        "lint",
                        "if ls .eslintrc* eslint.config.* >/dev/null 2>&1; then PATH=/node_modules/.bin:$PATH eslint .; else echo 'no eslint config; skip'; fi",
                        true
                    ),
                    ("test", "npm test --if-present", true),
                ]
            );
        }
    }

    #[test]
    fn example_containerized_impl_lsp_lang_is_auto() {
        // Check both configs symmetrically.
        for raw in [
            include_str!("../../../examples/a2a-bridge.containerized.toml"),
            include_str!("../../../examples/a2a-bridge.containerized.podman.toml"),
        ] {
            let cfg = RegistryConfig::parse(raw).unwrap();
            let impl_agent = cfg
                .agents
                .iter()
                .find(|a| a.id == "impl")
                .expect("impl agent present");
            let lsp = impl_agent
                .mcp
                .iter()
                .find(|m| m.name == "lsp")
                .expect("lsp mcp server present");
            let lang_pos = lsp
                .args
                .iter()
                .position(|a| a == "--lang")
                .expect("--lang arg present");
            assert_eq!(lsp.args[lang_pos + 1], "auto", "--lang value must be auto");
            // M2 wiring landed: CARGO_HOME + CARGO_NET_OFFLINE come from the rust profile's
            // lsp_env (injected at runtime by apply_lsp_env) -- they must NOT be in the static config.
            assert!(
                !lsp.env.iter().any(|e| e.name == "CARGO_HOME"),
                "CARGO_HOME must not be in impl lsp config env (now injected from profile)"
            );
            assert!(
                !lsp.env.iter().any(|e| e.name == "CARGO_NET_OFFLINE"),
                "CARGO_NET_OFFLINE must not be in impl lsp config env (now injected from profile)"
            );
            // LSP_MCP_LOG must remain in the static config (not profile-owned).
            assert!(
                lsp.env.iter().any(|e| e.name == "LSP_MCP_LOG"),
                "LSP_MCP_LOG must still be in impl lsp config env"
            );
        }
    }

    #[test]
    fn review_config_parses_workflow_and_defaults() {
        let c = RegistryConfig::parse(
            "default=\"x\"\n[server]\naddr=\"127.0.0.1:8080\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n[review]\nworkflow=\"implement-review\"\n",
        )
        .unwrap();
        let r = c.review.as_ref().unwrap().to_config().unwrap();
        assert_eq!(r.workflow.as_str(), "implement-review");
        assert_eq!(r.max_output_bytes, 16 * 1024);
        assert_eq!(r.timeout, std::time::Duration::from_secs(300));
    }

    #[test]
    fn review_config_defaults_workflow_when_absent() {
        let c = RegistryConfig::parse(
            "default=\"x\"\n[server]\naddr=\"127.0.0.1:8080\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n[review]\n",
        )
        .unwrap();
        assert_eq!(
            c.review
                .as_ref()
                .unwrap()
                .to_config()
                .unwrap()
                .workflow
                .as_str(),
            "implement-review"
        );
    }

    #[test]
    fn review_config_rejects_malformed_workflow_id() {
        let c = RegistryConfig::parse(
            "default=\"x\"\n[server]\naddr=\"127.0.0.1:8080\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n[review]\nworkflow=\"\"\n",
        )
        .unwrap();
        assert!(c.review.as_ref().unwrap().to_config().is_err());
    }

    #[test]
    fn implement_config_defaults_when_absent() {
        let lc = ImplementToml {
            max_attempts: None,
            fix_workflow: None,
            max_session_respawns: None,
            ..Default::default()
        }
        .to_config()
        .unwrap();
        assert_eq!(lc.max_attempts, 3);
        assert_eq!(lc.fix_workflow.as_str(), "implement-fix");
        assert_eq!(lc.max_session_respawns, 3);
        assert_eq!(LoopConfig::default().max_attempts, 3);
        assert_eq!(LoopConfig::default().fix_workflow.as_str(), "implement-fix");
        assert_eq!(LoopConfig::default().max_session_respawns, 3);
    }

    #[test]
    fn implement_config_max_attempts_zero_is_error() {
        assert!(ImplementToml {
            max_attempts: Some(0),
            fix_workflow: None,
            max_session_respawns: None,
            ..Default::default()
        }
        .to_config()
        .is_err());
    }

    #[test]
    fn implement_config_clamps_above_hard_max() {
        let lc = ImplementToml {
            max_attempts: Some(99),
            fix_workflow: None,
            max_session_respawns: None,
            ..Default::default()
        }
        .to_config()
        .unwrap();
        assert_eq!(lc.max_attempts, 10);
    }

    #[test]
    fn implement_config_custom_fix_workflow_and_malformed() {
        let lc = ImplementToml {
            max_attempts: Some(2),
            fix_workflow: Some("my-fix".into()),
            max_session_respawns: None,
            ..Default::default()
        }
        .to_config()
        .unwrap();
        assert_eq!(lc.max_attempts, 2);
        assert_eq!(lc.fix_workflow.as_str(), "my-fix");
        assert!(ImplementToml {
            max_attempts: None,
            fix_workflow: Some("".into()),
            max_session_respawns: None,
            ..Default::default()
        }
        .to_config()
        .is_err());
    }

    #[test]
    fn implement_config_max_session_respawns_defaults_and_clamps() {
        let lc = ImplementToml {
            max_attempts: None,
            fix_workflow: None,
            max_session_respawns: Some(99),
            ..Default::default()
        }
        .to_config()
        .unwrap();
        assert_eq!(lc.max_session_respawns, RESPAWN_HARD_MAX);

        let lc = ImplementToml {
            max_attempts: None,
            fix_workflow: None,
            max_session_respawns: Some(0),
            ..Default::default()
        }
        .to_config()
        .unwrap();
        assert_eq!(lc.max_session_respawns, 0);
    }

    #[test]
    fn clone_config_settings_default_and_validate_exact_extra_keys() {
        let base = "default='x'\n[[agents]]\nid='x'\ncmd='echo'\n[server]\n";
        let defaults = ImplementToml::default().to_config().unwrap();
        assert!(defaults.clone_config.enabled);
        assert!(defaults.clone_config.extra_keys.is_empty());
        let parsed = RegistryConfig::parse(&format!("{base}\n[implement]\nclone_config_guard=false\nclone_config_extra_keys=['CORE.AutoCrLf']\n")).unwrap();
        let policy = parsed
            .implement
            .as_ref()
            .unwrap()
            .to_config()
            .unwrap()
            .clone_config;
        assert!(!policy.enabled);
        assert_eq!(policy.extra_keys, ["CORE.AutoCrLf"]);
        parsed.into_snapshot().unwrap();
        for key in ["", "branch.*.merge", "remote.?.url", "core."] {
            let cfg = RegistryConfig::parse(&format!(
                "{base}\n[implement]\nclone_config_extra_keys=['{key}']\n"
            ))
            .unwrap();
            assert!(cfg.into_snapshot().is_err(), "{key:?}");
        }
    }

    #[test]
    fn implement_block_parses_from_toml() {
        let c = RegistryConfig::parse(
            "default=\"x\"\n[server]\naddr=\"127.0.0.1:8080\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n\
             [implement]\nmax_attempts=2\nfix_workflow=\"implement-fix\"\nmax_session_respawns=4\n",
        )
        .unwrap();
        let lc = c.implement.as_ref().unwrap().to_config().unwrap();
        assert_eq!(lc.max_attempts, 2);
        assert_eq!(lc.max_session_respawns, 4);
        let c2 = RegistryConfig::parse(
            "default=\"x\"\n[server]\naddr=\"127.0.0.1:8080\"\n[[agents]]\nid=\"x\"\ncmd=\"echo\"\n",
        )
        .unwrap();
        assert!(c2.implement.is_none());
    }

    #[test]
    fn api_entry_parses_without_cmd() {
        let toml = "default=\"ollama\"\n[[agents]]\nid=\"ollama\"\nkind=\"api\"\nbase_url=\"http://localhost:11434/v1\"\nmodel=\"qwen3.5:9b\"\n[server]\naddr=\"127.0.0.1:8080\"\n";
        let snap = RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .unwrap();
        let e = snap
            .entries
            .iter()
            .find(|e| e.id.as_str() == "ollama")
            .unwrap();
        assert!(e.cmd.is_none());
        assert_eq!(e.base_url.as_deref(), Some("http://localhost:11434/v1"));
        assert!(!snap.allowed_cmds.iter().any(|c| c.is_empty()));
    }

    #[test]
    fn api_entry_with_cmd_is_rejected() {
        let toml = "default=\"x\"\n[[agents]]\nid=\"x\"\nkind=\"api\"\nbase_url=\"http://h/v1\"\ncmd=\"nope\"\n[server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .is_err());
    }

    #[test]
    fn acp_entry_without_cmd_is_rejected() {
        let toml = "default=\"x\"\n[[agents]]\nid=\"x\"\nkind=\"acp\"\n[server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(RegistryConfig::parse(toml)
            .unwrap()
            .into_snapshot()
            .is_err());
    }

    // -----------------------------------------------------------------------
    // Task 7 (W1): [[workflows]] boot-load config
    // -----------------------------------------------------------------------

    const AGENTS_HEADER: &str =
        "default = \"codex\"\n[[agents]]\nid = \"codex\"\ncmd = \"codex-acp\"\n";
    const SERVER_FOOTER: &str = "[server]\naddr = \"127.0.0.1:8080\"\n";

    // ===== E8a — Named Prompt Registry (T2..T5) =====

    #[test]
    fn prompts_block_parses_file_text_and_description() {
        let toml = format!(
            "{AGENTS_HEADER}\n\
             [[prompts]]\nid = \"rev\"\nfile = \"r.md\"\ndescription = \"reviewer\"\n\
             [[prompts]]\nid = \"smoke\"\ntext = \"hi\"\n{SERVER_FOOTER}"
        );
        let cfg: RegistryConfig = toml::from_str(&toml).expect("parse");
        assert_eq!(cfg.prompts.len(), 2);
        assert_eq!(cfg.prompts[0].id, "rev");
        assert_eq!(cfg.prompts[0].file.as_deref(), Some("r.md"));
        assert_eq!(cfg.prompts[0].description.as_deref(), Some("reviewer"));
        assert_eq!(cfg.prompts[1].text.as_deref(), Some("hi"));
    }

    #[test]
    fn node_accepts_prompt_ref_prompt_file_and_prompt_text_independently() {
        let by_ref: WorkflowNodeToml =
            toml::from_str("id=\"n\"\nagent=\"a\"\nprompt=\"rev\"\n").unwrap();
        assert_eq!(by_ref.prompt.as_deref(), Some("rev"));
        assert!(by_ref.prompt_file.is_none());
        assert!(by_ref.prompt_text.is_none());
        let by_file: WorkflowNodeToml =
            toml::from_str("id=\"n\"\nagent=\"a\"\nprompt_file=\"p.md\"\n").unwrap();
        assert_eq!(by_file.prompt_file.as_deref(), Some("p.md"));
        assert!(by_file.prompt.is_none());
        assert!(by_file.prompt_text.is_none());
        let by_text: WorkflowNodeToml =
            toml::from_str("id=\"n\"\nagent=\"a\"\nprompt_text=\"hello\"\n").unwrap();
        assert_eq!(by_text.prompt_text.as_deref(), Some("hello"));
        assert!(by_text.prompt.is_none());
        assert!(by_text.prompt_file.is_none());
        let neither: WorkflowNodeToml = toml::from_str("id=\"n\"\nagent=\"a\"\n").unwrap();
        assert!(
            neither.prompt.is_none()
                && neither.prompt_file.is_none()
                && neither.prompt_text.is_none()
        );
    }

    #[test]
    fn node_parses_harvest_sanitization_and_rejects_unknown_fields() {
        let with_mode: WorkflowNodeToml = toml::from_str(
            "id=\"n\"\nagent=\"a\"\nprompt=\"rev\"\nharvest_sanitization=\"attested_prefix_v1\"\n",
        )
        .unwrap();
        assert_eq!(
            with_mode.harvest_sanitization,
            Some(HarvestSanitizationMode::AttestedPrefixV1)
        );

        let unknown = toml::from_str::<WorkflowNodeToml>(
            "id=\"n\"\nagent=\"a\"\nprompt=\"rev\"\nunexpected=1\n",
        );
        assert!(
            unknown.is_err(),
            "workflow node unknown fields must be rejected"
        );
    }

    #[test]
    fn load_workflows_snapshots_harvest_sanitization_modes() {
        let toml = format!(
            "{AGENTS_HEADER}
\
             [[workflows]]
id=\"w\"
\
             [[workflows.nodes]]
id=\"a\"
agent=\"codex\"
prompt_text=\"A {{input}}\"
inputs=[]
\
             [[workflows.nodes]]
id=\"b\"
agent=\"codex\"
prompt_text=\"B {{a}}\"
inputs=[\"a\"]
harvest_sanitization=\"attested_prefix_v1\"
\
             {SERVER_FOOTER}"
        );
        let cfg: RegistryConfig = toml::from_str(&toml).expect("parse");
        let workflows = cfg.load_workflows(Path::new(".")).expect("load workflows");
        let workflow_id = bridge_core::ids::WorkflowId::parse("w").unwrap();
        let graph = workflows.get(&workflow_id).unwrap();
        assert_eq!(
            graph.nodes[0].harvest_sanitization,
            Some(HarvestSanitizationMode::Off)
        );
        assert_eq!(
            graph.nodes[1].harvest_sanitization,
            Some(HarvestSanitizationMode::AttestedPrefixV1)
        );
    }

    /// §6/§15.2-16 (MAJOR 2): `harvest_sanitization` is a NODE key. Misplaced
    /// at the config root or on a `[[workflows]]` table it must be a hard
    /// unknown-field parse error, never silently ignored.
    #[test]
    fn misplaced_harvest_sanitization_is_a_parse_error_at_root_and_workflow_level() {
        fn assert_rejected(label: &str, raw: String) {
            let err = match toml::from_str::<RegistryConfig>(&raw) {
                Ok(_) => panic!("{label} harvest_sanitization must fail loudly"),
                Err(err) => err,
            };
            assert!(
                err.to_string().contains("harvest_sanitization"),
                "{label} error must name the offending key, got: {err}"
            );
        }

        // Root-level bare keys must precede any table header to sit at the
        // TOML document root (after `[[agents]]` they would belong to the
        // agent entry instead).
        assert_rejected(
            "root-level",
            format!("harvest_sanitization=\"attested_prefix_v1\"\n{AGENTS_HEADER}{SERVER_FOOTER}"),
        );

        assert_rejected(
            "agent-level",
            format!(
                "default = \"codex\"\n[[agents]]\nid = \"codex\"\ncmd = \"codex-acp\"\nharvest_sanitization=\"attested_prefix_v1\"\n{SERVER_FOOTER}"
            ),
        );

        assert_rejected(
            "workflow-level",
            format!(
                "{AGENTS_HEADER}\
                 [[workflows]]
id=\"w\"
harvest_sanitization=\"attested_prefix_v1\"
\
                 [[workflows.nodes]]
id=\"a\"
agent=\"codex\"
prompt_text=\"A {{input}}\"
inputs=[]
\
                 {SERVER_FOOTER}"
            ),
        );
    }

    #[test]
    fn misplaced_harvest_sanitization_is_rejected_in_remaining_config_containers() {
        fn assert_rejected(label: &str, raw: String) {
            let err = match toml::from_str::<RegistryConfig>(&raw) {
                Ok(_) => panic!("{label} harvest_sanitization must fail loudly"),
                Err(err) => err,
            };
            assert!(
                err.to_string().contains("harvest_sanitization"),
                "{label} error must name the offending key, got: {err}"
            );
        }

        assert_rejected(
            "batch",
            format!(
                "{AGENTS_HEADER}{SERVER_FOOTER}[batch]\nmax_concurrent=2\nharvest_sanitization=\"attested_prefix_v1\"\n"
            ),
        );
        assert_rejected(
            "workflow retry",
            format!(
                "{AGENTS_HEADER}\
                 [[workflows]]
id=\"w\"
\
                 [[workflows.nodes]]
id=\"a\"
agent=\"codex\"
prompt_text=\"A {{input}}\"
inputs=[]
\
                 [workflows.nodes.retry]
max_attempts=2
backoff_ms=1
harvest_sanitization=\"attested_prefix_v1\"
\
                 {SERVER_FOOTER}"
            ),
        );
        assert_rejected(
            "server",
            format!(
                "{AGENTS_HEADER}[server]\naddr = \"127.0.0.1:8080\"\nharvest_sanitization=\"attested_prefix_v1\"\n"
            ),
        );
        assert_rejected(
            "store",
            format!(
                "{AGENTS_HEADER}{SERVER_FOOTER}[store]\npath=\"/tmp/tasks.jsonl\"\nharvest_sanitization=\"attested_prefix_v1\"\n"
            ),
        );
        assert_rejected(
            "merge",
            format!(
                "{AGENTS_HEADER}{SERVER_FOOTER}[merge]\ntarget_ref=\"main\"\nharvest_sanitization=\"attested_prefix_v1\"\n"
            ),
        );
    }

    #[test]
    fn resolve_prompt_registry_file_text_and_errors() {
        use bridge_core::ids::PromptId;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.md"), "REVIEW {{input}}").unwrap();
        let ok = vec![
            PromptEntryToml {
                id: "rev".into(),
                file: Some("r.md".into()),
                text: None,
                description: Some("d".into()),
            },
            PromptEntryToml {
                id: "s".into(),
                file: None,
                text: Some("hi".into()),
                description: None,
            },
            PromptEntryToml {
                id: "e".into(),
                file: None,
                text: Some("".into()),
                description: None,
            },
        ];
        let reg = resolve_prompt_registry(&ok, dir.path()).unwrap();
        assert_eq!(
            reg.get(&PromptId::parse("rev").unwrap()).unwrap().template,
            "REVIEW {{input}}"
        );
        assert_eq!(
            reg.get(&PromptId::parse("s").unwrap()).unwrap().template,
            "hi"
        );
        assert_eq!(
            reg.get(&PromptId::parse("e").unwrap()).unwrap().template,
            ""
        ); // empty permitted
        assert!(resolve_prompt_registry(
            &[PromptEntryToml {
                id: "x".into(),
                file: Some("r.md".into()),
                text: Some("t".into()),
                description: None
            }],
            dir.path()
        )
        .is_err());
        assert!(resolve_prompt_registry(
            &[PromptEntryToml {
                id: "x".into(),
                file: None,
                text: None,
                description: None
            }],
            dir.path()
        )
        .is_err());
        assert!(resolve_prompt_registry(
            &[
                PromptEntryToml {
                    id: "d".into(),
                    file: None,
                    text: Some("a".into()),
                    description: None
                },
                PromptEntryToml {
                    id: "d".into(),
                    file: None,
                    text: Some("b".into()),
                    description: None
                }
            ],
            dir.path()
        )
        .is_err());
        assert!(resolve_prompt_registry(
            &[PromptEntryToml {
                id: "m".into(),
                file: Some("missing.md".into()),
                text: None,
                description: None
            }],
            dir.path()
        )
        .is_err());
    }

    #[test]
    fn load_workflows_resolves_named_prompt_and_is_byte_identical_to_prompt_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.md"), "REVIEW {{input}}\n").unwrap();
        let named = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
             [[prompts]]\nid=\"rev\"\nfile=\"r.md\"\n\
             [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt=\"rev\"\ninputs=[]\n\
             [server]\naddr=\"127.0.0.1:8080\"\n";
        let by_file = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
             [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt_file=\"r.md\"\ninputs=[]\n\
             [server]\naddr=\"127.0.0.1:8080\"\n";
        let by_text = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
             [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt_text=\"REVIEW {{input}}\\n\"\ninputs=[]\n\
             [server]\naddr=\"127.0.0.1:8080\"\n";
        let g_named = toml::from_str::<RegistryConfig>(named)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap();
        let g_file = toml::from_str::<RegistryConfig>(by_file)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap();
        let g_text = toml::from_str::<RegistryConfig>(by_text)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap();
        let w = bridge_core::ids::WorkflowId::parse("w").unwrap();
        assert_eq!(
            g_named.get(&w).unwrap().nodes[0].prompt_template,
            g_file.get(&w).unwrap().nodes[0].prompt_template
        );
        assert_eq!(
            g_named.get(&w).unwrap().nodes[0].prompt_template,
            g_text.get(&w).unwrap().nodes[0].prompt_template
        );
        assert_eq!(
            g_named.get(&w).unwrap().nodes[0].prompt_template,
            "REVIEW {{input}}\n"
        );
    }

    #[test]
    fn migrated_named_graph_byte_identical_to_prompt_file_for_file_backed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rev.md"),
            "You are a reviewer.\n{{input}}\n",
        )
        .unwrap();
        let old = "default=\"c\"\n[[agents]]\nid=\"c\"\ncmd=\"codex-acp\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"a\"\nagent=\"c\"\nprompt_file=\"rev.md\"\ninputs=[]\n\
            [[workflows.nodes]]\nid=\"b\"\nagent=\"c\"\nprompt_file=\"rev.md\"\ninputs=[\"a\"]\n[server]\naddr=\"127.0.0.1:8080\"\n";
        let new = "default=\"c\"\n[[agents]]\nid=\"c\"\ncmd=\"codex-acp\"\n[[prompts]]\nid=\"rev\"\nfile=\"rev.md\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"a\"\nagent=\"c\"\nprompt=\"rev\"\ninputs=[]\n\
            [[workflows.nodes]]\nid=\"b\"\nagent=\"c\"\nprompt=\"rev\"\ninputs=[\"a\"]\n[server]\naddr=\"127.0.0.1:8080\"\n";
        let go = toml::from_str::<RegistryConfig>(old)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap();
        let gn = toml::from_str::<RegistryConfig>(new)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap();
        let w = bridge_core::ids::WorkflowId::parse("w").unwrap();
        for node in ["a", "b"] {
            let n = bridge_core::ids::NodeId::parse(node).unwrap();
            let fo = go
                .get(&w)
                .unwrap()
                .nodes
                .iter()
                .find(|x| x.id == n)
                .unwrap();
            let fn_ = gn
                .get(&w)
                .unwrap()
                .nodes
                .iter()
                .find(|x| x.id == n)
                .unwrap();
            assert_eq!(fo.id, fn_.id);
            assert_eq!(fo.agent, fn_.agent);
            assert_eq!(fo.prompt_template, fn_.prompt_template);
            assert_eq!(fo.inputs, fn_.inputs);
            assert_eq!(fo.retry, fn_.retry);
        }
    }

    #[test]
    fn migrated_example_named_prompts_match_pre_migration_bodies() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("repo root")
            .to_path_buf();

        let file_expectations = [
            (
                "examples/a2a-bridge.workflows.toml",
                "code-review",
                "review",
                "prompts/review-sol-risk.md",
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "spec-review",
                "rigor",
                "prompts/spec-review-rigor.md",
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "spec-review",
                "soundness",
                "prompts/spec-review-soundness.md",
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "spec-review",
                "synth",
                "prompts/spec-review-synth.md",
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "plan-review",
                "exec",
                "prompts/plan-review-exec.md",
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "plan-review",
                "coverage",
                "prompts/plan-review-coverage.md",
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "plan-review",
                "synth",
                "prompts/plan-review-synth.md",
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review",
                "reviewer_codex",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review",
                "reviewer_claude",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review-light",
                "reviewer",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review-thorough",
                "reviewer_codex_draft",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review-thorough",
                "reviewer_claude_draft",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review",
                "reviewer_codex",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review",
                "reviewer_claude",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review-light",
                "reviewer",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review-thorough",
                "reviewer_codex_draft",
                "prompts/review-implement.md",
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review-thorough",
                "reviewer_claude_draft",
                "prompts/review-implement.md",
            ),
        ];

        for (config_rel, workflow, node, prompt_rel) in file_expectations {
            let expected = std::fs::read_to_string(root.join(prompt_rel)).unwrap();
            assert_example_node_prompt(&root, config_rel, workflow, node, &expected);
        }

        let smoke_reply = std::fs::read_to_string(root.join("prompts/smoke-reply.md")).unwrap();
        for config_rel in [
            "examples/a2a-bridge.containerized.toml",
            "examples/a2a-bridge.containerized.podman.toml",
        ] {
            for workflow in ["smoke-ollama", "smoke-ollama-cloud"] {
                assert_example_node_prompt(&root, config_rel, workflow, "go", &smoke_reply);
            }
        }

        let shape_expectations: &[(&str, &str, &str, &str, &[&str])] = &[
            (
                "examples/a2a-bridge.workflows.toml",
                "code-review",
                "review",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "spec-review",
                "rigor",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "spec-review",
                "soundness",
                "claude",
                &[],
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "spec-review",
                "synth",
                "claude",
                &["rigor", "soundness"],
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "plan-review",
                "exec",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "plan-review",
                "coverage",
                "claude",
                &[],
            ),
            (
                "examples/a2a-bridge.workflows.toml",
                "plan-review",
                "synth",
                "claude",
                &["exec", "coverage"],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review",
                "reviewer_codex",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review",
                "reviewer_claude",
                "claude",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review-light",
                "reviewer",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review-thorough",
                "reviewer_codex_draft",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "implement-review-thorough",
                "reviewer_claude_draft",
                "claude",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "smoke-ollama",
                "go",
                "ollama",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.toml",
                "smoke-ollama-cloud",
                "go",
                "ollama-cloud",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review",
                "reviewer_codex",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review",
                "reviewer_claude",
                "claude",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review-light",
                "reviewer",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review-thorough",
                "reviewer_codex_draft",
                "codex",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "implement-review-thorough",
                "reviewer_claude_draft",
                "claude",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "smoke-ollama",
                "go",
                "ollama",
                &[],
            ),
            (
                "examples/a2a-bridge.containerized.podman.toml",
                "smoke-ollama-cloud",
                "go",
                "ollama-cloud",
                &[],
            ),
        ];
        for &(config_rel, workflow, node, agent, inputs) in shape_expectations {
            assert_example_node_shape(&root, config_rel, workflow, node, agent, inputs);
        }
    }

    fn assert_example_node_prompt(
        root: &std::path::Path,
        config_rel: &str,
        workflow: &str,
        node: &str,
        expected: &str,
    ) {
        let config_path = root.join(config_rel);
        let cfg = RegistryConfig::parse(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let workflows = cfg.load_workflows(config_path.parent().unwrap()).unwrap();
        let workflow_id = bridge_core::ids::WorkflowId::parse(workflow).unwrap();
        let node_id = bridge_core::ids::NodeId::parse(node).unwrap();
        let actual = workflows
            .get(&workflow_id)
            .unwrap_or_else(|| panic!("{config_rel}: missing workflow {workflow}"))
            .nodes
            .iter()
            .find(|candidate| candidate.id == node_id)
            .unwrap_or_else(|| panic!("{config_rel}: workflow {workflow} missing node {node}"));
        assert_eq!(
            actual.prompt_template, expected,
            "{config_rel} workflow {workflow} node {node}"
        );
    }

    fn assert_example_node_shape(
        root: &std::path::Path,
        config_rel: &str,
        workflow: &str,
        node: &str,
        expected_agent: &str,
        expected_inputs: &[&str],
    ) {
        let config_path = root.join(config_rel);
        let cfg = RegistryConfig::parse(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let workflows = cfg.load_workflows(config_path.parent().unwrap()).unwrap();
        let workflow_id = bridge_core::ids::WorkflowId::parse(workflow).unwrap();
        let node_id = bridge_core::ids::NodeId::parse(node).unwrap();
        let actual = workflows
            .get(&workflow_id)
            .unwrap_or_else(|| panic!("{config_rel}: missing workflow {workflow}"))
            .nodes
            .iter()
            .find(|candidate| candidate.id == node_id)
            .unwrap_or_else(|| panic!("{config_rel}: workflow {workflow} missing node {node}"));
        assert_eq!(
            actual.agent.as_str(),
            expected_agent,
            "{config_rel} workflow {workflow} node {node} agent"
        );
        let actual_inputs = actual
            .inputs
            .iter()
            .map(|input| input.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            actual_inputs, expected_inputs,
            "{config_rel} workflow {workflow} node {node} inputs"
        );
        assert!(
            actual.retry.is_none(),
            "{config_rel} workflow {workflow} node {node} retry should stay unset"
        );
    }

    #[test]
    fn load_workflows_rejects_unknown_ref_dup_both_neither_and_bad_id() {
        let dir = tempfile::tempdir().unwrap();
        let unknown = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"beta\"\ntext=\"b\"\n[[prompts]]\nid=\"alpha\"\ntext=\"a\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt=\"ghost\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        let err = toml::from_str::<RegistryConfig>(unknown)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("ghost"), "names offending id: {err}");
        assert!(
            err.contains("alpha, beta"),
            "lists sorted available ids: {err}"
        );
        let both = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"rev\"\ntext=\"t\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt=\"rev\"\nprompt_file=\"x.md\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(toml::from_str::<RegistryConfig>(both)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
        let prompt_and_text = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"rev\"\ntext=\"t\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt=\"rev\"\nprompt_text=\"inline\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(toml::from_str::<RegistryConfig>(prompt_and_text)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
        let file_and_text = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt_file=\"x.md\"\nprompt_text=\"inline\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(toml::from_str::<RegistryConfig>(file_and_text)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
        let neither = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(toml::from_str::<RegistryConfig>(neither)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
        let bad_reg_id = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"bad id\"\ntext=\"x\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt=\"bad id\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(toml::from_str::<RegistryConfig>(bad_reg_id)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
        let bad_ref = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"codex\"\nprompt=\"bad id\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        assert!(toml::from_str::<RegistryConfig>(bad_ref)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
        let duplicate_workflow = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n1\"\nagent=\"codex\"\nprompt_text=\"one\"\ninputs=[]\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n2\"\nagent=\"codex\"\nprompt_text=\"two\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        let err = toml::from_str::<RegistryConfig>(duplicate_workflow)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate workflow id"), "{err}");
    }

    #[test]
    fn prompt_only_parse_ignores_unrelated_sections() {
        // an unknown agent would fail load_workflows, but prompt-only parse still reads prompts.
        let toml = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"rev\"\nfile=\"r.md\"\ndescription=\"d\"\n\
            [[workflows]]\nid=\"w\"\n[[workflows.nodes]]\nid=\"n\"\nagent=\"GHOST\"\nprompt=\"rev\"\ninputs=[]\n\
            [server]\naddr=\"127.0.0.1:8080\"\n";
        let prompts = parse_prompts_only(toml).unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].id, "rev");
    }

    #[test]
    fn worktrees_config_parses_and_preflight() {
        let toml = format!(
            "{AGENTS_HEADER}\n[worktrees]\nenabled = true\nroot = \"/tmp/a2a-wt-xyz\"\n{SERVER_FOOTER}"
        );
        let cfg: RegistryConfig = toml::from_str(&toml).unwrap();
        let w = cfg.worktrees.as_ref().unwrap();
        assert!(w.enabled);
        assert_eq!(w.root.as_deref(), Some("/tmp/a2a-wt-xyz"));
        assert!(
            preflight_worktrees_root(std::path::Path::new(env!("CARGO_MANIFEST_DIR")), None)
                .is_err(),
            "a root inside the a2a-bridge repo must be rejected"
        );
        assert!(
            preflight_worktrees_root(std::path::Path::new("/tmp/a2a-wt-xyz-clean"), None).is_ok()
        );
    }

    #[test]
    fn preflight_rejects_root_under_allowed_cwd_root() {
        let allowed = bridge_core::SessionCwd::parse("/tmp/a2a-allowed-xyz").unwrap();
        assert!(preflight_worktrees_root(
            std::path::Path::new("/tmp/a2a-allowed-xyz/wt"),
            Some(&allowed)
        )
        .is_err());
        assert!(preflight_worktrees_root(
            std::path::Path::new("/tmp/a2a-other-xyz"),
            Some(&allowed)
        )
        .is_ok());
    }

    #[test]
    fn parses_workflows_and_loads_prompts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "review {{input}}").unwrap();
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        let cfg = RegistryConfig::parse(&toml).unwrap();
        let wfs = cfg.load_workflows(dir.path()).unwrap();
        let g = wfs
            .get(&bridge_core::ids::WorkflowId::parse("wf1").unwrap())
            .unwrap();
        assert_eq!(g.nodes[0].prompt_template, "review {{input}}");
        g.validate().unwrap();
    }

    #[test]
    fn workflow_node_retry_parses() {
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n\
            retry = {{ max_attempts = 3, backoff_ms = 250 }}\n{SERVER_FOOTER}"
        );
        let cfg = RegistryConfig::parse(&toml).unwrap();
        let r = cfg.workflows[0].nodes[0].retry.as_ref().unwrap();
        assert_eq!((r.max_attempts, r.backoff_ms), (3, 250));
        assert_eq!(r.backoff_cap_ms, None);
    }

    #[test]
    fn workflow_node_retry_maps_into_graph() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "review {{input}}").unwrap();
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n\
            retry = {{ max_attempts = 3, backoff_ms = 250 }}\n{SERVER_FOOTER}"
        );
        let cfg = RegistryConfig::parse(&toml).unwrap();
        let map = cfg.load_workflows(dir.path()).unwrap();
        let g = map
            .get(&bridge_core::ids::WorkflowId::parse("wf1").unwrap())
            .unwrap();
        assert_eq!(
            g.nodes[0].retry,
            Some(bridge_workflow::graph::RetryPolicy {
                max_attempts: 3,
                backoff_ms: 250,
                backoff_cap_ms: None,
            })
        );
    }

    #[test]
    fn workflow_r2f1a_controls_parse_with_true_omission_and_exact_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "review {{input}}").unwrap();
        let declared = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            task_class = \"review_high_xhigh\"\nliveness_profile = \"review_high_xhigh_v1\"\n\
            fan_out_policy = \"fail_fast\"\nsynthesis_mode = \"strict\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        let graph = RegistryConfig::parse(&declared)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap()
            .remove(&bridge_core::ids::WorkflowId::parse("wf1").unwrap())
            .unwrap();
        let controls = graph.controls.as_ref().unwrap();
        assert_eq!(
            controls.task_class,
            Some(bridge_core::execution_policy::TaskClassV1::ReviewHighXhigh)
        );
        assert_eq!(
            controls.liveness_profile,
            Some(bridge_core::execution_policy::LivenessProfileIdV1::ReviewHighXhighV1)
        );
        assert_eq!(
            controls.fan_out,
            Some(bridge_core::execution_policy::FanOutPolicyV1::FailFast)
        );
        assert_eq!(
            controls.synthesis,
            Some(bridge_core::execution_policy::SynthesisModeV1::Strict)
        );

        let omitted = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf2\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        let graph = RegistryConfig::parse(&omitted)
            .unwrap()
            .load_workflows(dir.path())
            .unwrap()
            .remove(&bridge_core::ids::WorkflowId::parse("wf2").unwrap())
            .unwrap();
        assert!(graph.controls.is_none());
    }

    /// Activity liveness I2a: `[[workflows]] silence_cutoff = "off" | <secs>` reaches the declared
    /// controls through the shared checked parser. `off` (and `0`) stays an explicit off, distinct
    /// from absence; 30 days is accepted; 30 days + 1 s, `u64::MAX` and anything but whole
    /// seconds or `"off"` are refused.
    #[test]
    fn workflow_silence_cutoff_parses_through_the_shared_checked_parser() {
        use bridge_core::turn_liveness::LivenessOverrideV1;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "review {{input}}").unwrap();
        let load = |value: &str| {
            let toml = format!(
                "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\nsilence_cutoff = {value}\n\
                [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
            );
            RegistryConfig::parse(&toml)
                .and_then(|cfg| cfg.load_workflows(dir.path()))
                .map(|mut map| {
                    map.remove(&bridge_core::ids::WorkflowId::parse("wf1").unwrap())
                        .unwrap()
                        .controls
                        .clone()
                        .expect("a declared silence_cutoff is a declared control")
                        .silence_cutoff
                })
                .map_err(|error| error.to_string())
        };

        assert_eq!(load("\"off\""), Ok(Some(LivenessOverrideV1::Off)));
        assert_eq!(load("0"), Ok(Some(LivenessOverrideV1::Off)));
        assert_eq!(load("1200"), Ok(Some(LivenessOverrideV1::Ms(1_200_000))));
        assert_eq!(
            load("2592000"),
            Ok(Some(LivenessOverrideV1::Ms(2_592_000_000))),
            "30 days is the longest accepted duration"
        );
        let over = load("2592001").unwrap_err();
        assert!(
            over.contains("silence_cutoff") && over.contains("30 days"),
            "{over}"
        );
        for refused in [
            "18446744073709551615",
            "-1",
            "\"30m\"",
            "\"OFF\"",
            "\"1200\"",
            "12.5",
        ] {
            assert!(
                load(refused).is_err(),
                "silence_cutoff = {refused} must be refused"
            );
        }
    }

    #[test]
    fn workflow_fixed_grace_requires_exactly_one_positive_duration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "review {{input}}").unwrap();
        let missing = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\nfan_out_policy = \"fixed_grace\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        assert!(
            RegistryConfig::parse(&missing).is_err()
                || RegistryConfig::parse(&missing)
                    .unwrap()
                    .load_workflows(dir.path())
                    .is_err()
        );
    }

    #[test]
    fn workflow_node_selection_parsing_and_kind_validation() {
        let config = |kind: &str, fields: &str| {
            format!(
                r#"
            default = "one"
            [[agents]]
            id = "one"
            kind = "{kind}"
            [[workflows]]
            id = "wf"
            [[workflows.nodes]]
            id = "a"
            agent = "one"
            prompt_text = "go"
            {fields}
            [server]
            addr = "127.0.0.1:8080"
        "#
            )
        };
        for kind in ["acp", "container_rw"] {
            let cfg = RegistryConfig::parse(&config(
                kind,
                "model = 'kimi'\neffort = 'high'\nmode = 'code'",
            ))
            .unwrap();
            let nodes = cfg.load_workflows(std::path::Path::new(".")).unwrap();
            let node = &nodes.values().next().unwrap().nodes[0];
            assert_eq!(node.model.as_deref(), Some("kimi"));
            assert_eq!(node.effort, Some(bridge_core::domain::Effort::High));
            assert_eq!(node.mode.as_deref(), Some("code"));
        }
        assert!(RegistryConfig::parse(&config("acp", "effort = 'bogus'")).is_err());
        for field in ["effort = 'high'", "mode = 'code'"] {
            let cfg = RegistryConfig::parse(&config("api", field)).unwrap();
            assert!(cfg
                .load_workflows(std::path::Path::new("."))
                .unwrap_err()
                .to_string()
                .contains("api supports model only"));
        }
        let cfg = RegistryConfig::parse(&config("api", "model = 'deepseek'")).unwrap();
        assert_eq!(
            cfg.load_workflows(std::path::Path::new("."))
                .unwrap()
                .values()
                .next()
                .unwrap()
                .nodes[0]
                .model
                .as_deref(),
            Some("deepseek")
        );
    }

    #[test]
    fn parses_workflow_panel_weights() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "go {{input}} {{workflow.weights}}").unwrap();
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"panel\"\n[workflows.panel]\nweights = {{ usage = 0.2, benefit = 0.4 }}\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        let cfg = RegistryConfig::parse(&toml).unwrap();
        let map = cfg.load_workflows(dir.path()).unwrap();
        let g = map
            .get(&bridge_core::ids::WorkflowId::parse("panel").unwrap())
            .unwrap();
        assert_eq!(g.panel.as_ref().unwrap().weights["benefit"], 0.4);
    }

    #[test]
    fn shipped_panel_config_loads_and_wires_reserved_vars() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let raw = std::fs::read_to_string(base.join("a2a-bridge.panel.toml")).unwrap();
        let cfg = RegistryConfig::parse(&raw).unwrap();
        let map = cfg.load_workflows(&base).unwrap();
        let g = map
            .get(&bridge_core::ids::WorkflowId::parse("panel").unwrap())
            .expect("panel workflow present");
        assert!(g.panel.as_ref().unwrap().weights.contains_key("usage"));
        let synth = g.nodes.iter().find(|n| n.id.as_str() == "synth").unwrap();
        assert!(synth.prompt_template.contains("{{workflow.costs}}"));
        assert!(synth.prompt_template.contains("{{workflow.weights}}"));
        g.validate().unwrap();
    }

    #[test]
    fn workflow_unknown_agent_rejected_at_boot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "x").unwrap();
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"ghost\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        assert!(RegistryConfig::parse(&toml)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
    }

    #[test]
    fn workflow_missing_prompt_file_fails_loud() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            [[workflows.nodes]]\nid = \"only\"\nagent = \"codex\"\nprompt_file = \"nope.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        assert!(RegistryConfig::parse(&toml)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
    }

    #[test]
    fn workflow_bad_dag_fails_loud() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "x").unwrap();
        let toml = format!(
            "{AGENTS_HEADER}\n[[workflows]]\nid = \"wf1\"\n\
            [[workflows.nodes]]\nid = \"a\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n\
            [[workflows.nodes]]\nid = \"b\"\nagent = \"codex\"\nprompt_file = \"p.md\"\ninputs = []\n{SERVER_FOOTER}"
        );
        assert!(RegistryConfig::parse(&toml)
            .unwrap()
            .load_workflows(dir.path())
            .is_err());
    }
}

#[cfg(test)]
mod session_cwd_cfg_tests {
    use super::*;

    #[test]
    fn agent_session_cwd_and_allowed_root_parse() {
        let cfg: RegistryConfig = RegistryConfig::parse(
            "default=\"a\"\nallowed_cwd_root=\"/work\"\n[[agents]]\nid=\"a\"\ncmd=\"x\"\ncwd=\"/host\"\nsession_cwd=\"/work/r\"\n[server]\naddr=\"127.0.0.1:8080\"\n",
        ).unwrap();
        let a = cfg.agents.iter().find(|a| a.id == "a").unwrap();
        assert_eq!(a.cwd.as_deref(), Some("/host"));
        assert_eq!(a.session_cwd.as_deref(), Some("/work/r"));
        assert_eq!(cfg.allowed_cwd_root.as_deref(), Some("/work"));
        let cfg2: RegistryConfig = RegistryConfig::parse(
            "default=\"a\"\n[[agents]]\nid=\"a\"\ncmd=\"x\"\n[server]\naddr=\"127.0.0.1:8080\"\n",
        )
        .unwrap();
        assert_eq!(cfg2.agents[0].session_cwd, None);
        assert_eq!(cfg2.allowed_cwd_root, None);
    }
}

#[cfg(test)]
mod store_cfg_tests {
    use super::*;

    #[test]
    fn warm_idle_ttl_defaults_and_overrides() {
        let base = r#"
default = "a"
[[agents]]
id = "a"
cmd = "echo"
[server]
addr = "127.0.0.1:8080"
"#;
        let cfg: RegistryConfig = RegistryConfig::parse(base).unwrap();
        assert_eq!(cfg.server.warm_idle_ttl_secs, 1800);
        assert_eq!(cfg.server.adapter_idle_ttl_secs, 300);
        assert_eq!(cfg.server.warm_usage_warn_fraction, None);
        assert_eq!(cfg.server.compact_summarize_timeout_secs, None);
        assert_eq!(cfg.server.mcp_eof_grace_secs, None);
        assert_eq!(
            cfg.server.mcp_eof_grace(),
            std::time::Duration::from_secs(900)
        );

        let cfg2: RegistryConfig = RegistryConfig::parse(&format!(
            "{base}warm_idle_ttl_secs = 5\nadapter_idle_ttl_secs = 0\nwarm_usage_warn_fraction = 0.8\ncompact_summarize_timeout_secs = 7\nmcp_eof_grace_secs = 30\n"
        ))
        .unwrap();
        assert_eq!(cfg2.server.warm_idle_ttl_secs, 5);
        assert_eq!(cfg2.server.adapter_idle_ttl_secs, 0);
        assert_eq!(cfg2.server.warm_usage_warn_fraction, Some(0.8));
        assert_eq!(cfg2.server.compact_summarize_timeout_secs, Some(7));
        assert_eq!(cfg2.server.mcp_eof_grace_secs, Some(30));
        assert_eq!(
            cfg2.server.mcp_eof_grace(),
            std::time::Duration::from_secs(30)
        );
        let cfg_zero: RegistryConfig =
            RegistryConfig::parse(&format!("{base}mcp_eof_grace_secs = 0\n")).unwrap();
        assert_eq!(cfg_zero.server.mcp_eof_grace(), std::time::Duration::ZERO);

        let cfg3: RegistryConfig =
            RegistryConfig::parse(&format!("{base}adapter_idle_ttl_secs = 45\n")).unwrap();
        assert_eq!(cfg3.server.adapter_idle_ttl_secs, 45);
    }

    #[test]
    fn permission_policy_and_timeout_parse_with_absent_defaults() {
        let base = r#"
default = "a"
[[agents]]
id = "a"
cmd = "echo"
[server]
addr = "127.0.0.1:8080"
"#;
        let cfg: RegistryConfig = RegistryConfig::parse(base).unwrap();
        assert_eq!(cfg.server.permission_policy, None);
        assert_eq!(cfg.server.permission_timeout_ms, None);

        let cfg2: RegistryConfig = RegistryConfig::parse(&format!(
            "{base}permission_policy = \"defer\"\npermission_timeout_ms = 5000\n"
        ))
        .unwrap();
        assert_eq!(cfg2.server.permission_policy.as_deref(), Some("defer"));
        assert_eq!(cfg2.server.permission_timeout_ms, Some(5000));
    }

    #[test]
    fn store_path_parses_when_present() {
        let toml = r#"
default = "codex"
[server]
addr = "127.0.0.1:8080"
[store]
path = "/tmp/x.db"
"#;
        let cfg = RegistryConfig::parse(toml).unwrap();
        assert_eq!(cfg.store.unwrap().path, "/tmp/x.db");
    }

    #[test]
    fn store_absent_is_none() {
        let toml = "default = \"codex\"\n[server]\naddr = \"127.0.0.1:8080\"\n";
        let cfg = RegistryConfig::parse(toml).unwrap();
        assert!(cfg.store.is_none());
    }

    #[test]
    fn store_resume_attempt_cap_parses_and_defaults() {
        // present: resume_attempt_cap=5 round-trips to Some(5).
        let cfg: RegistryConfig = RegistryConfig::parse(
            "default = \"codex\"\n[server]\naddr = \"127.0.0.1:8080\"\n[store]\npath = \"x.db\"\nresume_attempt_cap = 5\n",
        )
        .unwrap();
        assert_eq!(cfg.store.as_ref().unwrap().resume_attempt_cap, Some(5));

        // absent → None (the .unwrap_or(3) default is applied at the call site).
        let cfg2: RegistryConfig = RegistryConfig::parse(
            "default = \"codex\"\n[server]\naddr = \"127.0.0.1:8080\"\n[store]\npath = \"x.db\"\n",
        )
        .unwrap();
        assert_eq!(cfg2.store.as_ref().unwrap().resume_attempt_cap, None);
    }

    #[test]
    fn parse_kind_accepts_container_rw() {
        assert_eq!(
            super::parse_kind("container_rw").unwrap(),
            bridge_core::domain::AgentKind::ContainerRw
        );
    }

    #[test]
    fn parse_kind_error_lists_container_rw() {
        let err = super::parse_kind("nope").unwrap_err();
        assert!(
            format!("{err:?}").contains("acp|api|container_rw"),
            "got: {err:?}"
        );
    }

    // ---- MCP (ADR-0028) ----------------------------------------------------

    fn mcp_toml(name: &str, command: &str, args: &[&str]) -> super::McpToml {
        super::McpToml {
            name: name.into(),
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: vec![],
        }
    }

    #[test]
    fn mcp_delivery_auto_detects_from_cmd_basename() {
        use bridge_core::mcp::McpDelivery;
        let r = |cmd: &str| super::resolve_mcp_delivery(None, Some(cmd), true, "a").unwrap();
        assert_eq!(r("claude-agent-acp"), McpDelivery::Acp);
        assert_eq!(r("/usr/bin/codex-acp"), McpDelivery::CodexNative); // path-qualified → basename
        assert_eq!(r("kiro-cli"), McpDelivery::KiroNative);
    }

    #[test]
    fn mcp_delivery_explicit_override_and_invalid() {
        use bridge_core::mcp::McpDelivery;
        assert_eq!(
            super::resolve_mcp_delivery(Some("kiro_native"), Some("codex-acp"), true, "a").unwrap(),
            McpDelivery::KiroNative
        );
        assert!(super::resolve_mcp_delivery(Some("bogus"), None, true, "a").is_err());
    }

    #[test]
    fn mcp_delivery_unknown_cmd_errors_only_when_mcp_present() {
        // With MCP servers + an unrecognized cmd and no override → hard error (don't guess).
        assert!(super::resolve_mcp_delivery(None, Some("weird-agent"), true, "a").is_err());
        // No MCP servers → delivery is irrelevant, defaults to Acp (no error).
        assert_eq!(
            super::resolve_mcp_delivery(None, Some("weird-agent"), false, "a").unwrap(),
            bridge_core::mcp::McpDelivery::Acp
        );
    }

    #[test]
    fn build_mcp_specs_accepts_valid_and_substitutes_later() {
        let specs = super::build_mcp_specs(
            &[mcp_toml("prism", "/opt/prism", &["--repo", "{cwd}"])],
            "a",
        )
        .unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "prism");
        assert_eq!(
            specs[0].args,
            vec!["--repo".to_string(), "{cwd}".to_string()]
        );
    }

    #[test]
    fn mcp_value_from_env_resolves_once_and_is_secret_silent_for_acp() {
        const VARIABLE: &str = "A2A_BRIDGE_TEST_MCP_SECRET_R2F1A";
        const SECRET: &str = "typed-secret-alpha";
        std::env::set_var(VARIABLE, SECRET);
        let raw = format!(
            "default=\"claude\"\n[[agents]]\nid=\"claude\"\ncmd=\"claude-agent-acp\"\n\
             [[agents.mcp]]\nname=\"private\"\ncommand=\"/opt/private\"\n\
             [[agents.mcp.env]]\nname=\"TOKEN\"\nvalue_from_env=\"{VARIABLE}\"\n[server]\n"
        );
        let snapshot = RegistryConfig::parse(&raw)
            .unwrap()
            .into_snapshot()
            .unwrap();
        std::env::remove_var(VARIABLE);
        let source = &snapshot.entries[0].mcp[0].env[0].1;
        assert!(source.is_secret());
        assert_eq!(source.delivery_value("/repo"), SECRET);
        assert!(!format!("{source:?}").contains(SECRET));
    }

    #[test]
    fn mcp_value_from_env_rejects_native_delivery_and_ambiguous_sources() {
        const VARIABLE: &str = "A2A_BRIDGE_TEST_MCP_SECRET_R2F1A_NATIVE";
        std::env::set_var(VARIABLE, "native-secret");
        let native = format!(
            "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
             [[agents.mcp]]\nname=\"private\"\ncommand=\"/opt/private\"\n\
             [[agents.mcp.env]]\nname=\"TOKEN\"\nvalue_from_env=\"{VARIABLE}\"\n[server]\n"
        );
        let result = RegistryConfig::parse(&native).and_then(RegistryConfig::into_snapshot);
        std::env::remove_var(VARIABLE);
        assert!(result.is_err());

        let both = "default=\"claude\"\n[[agents]]\nid=\"claude\"\ncmd=\"claude-agent-acp\"\n\
                    [[agents.mcp]]\nname=\"private\"\ncommand=\"/opt/private\"\n\
                    [[agents.mcp.env]]\nname=\"TOKEN\"\nvalue=\"public\"\nvalue_from_env=\"NOPE\"\n[server]\n";
        assert!(RegistryConfig::parse(both)
            .and_then(RegistryConfig::into_snapshot)
            .is_err());
    }

    #[test]
    fn build_mcp_specs_rejects_bad_inputs() {
        // duplicate name
        assert!(
            super::build_mcp_specs(&[mcp_toml("p", "/a", &[]), mcp_toml("p", "/b", &[])], "a")
                .is_err()
        );
        // brace in command
        assert!(super::build_mcp_specs(&[mcp_toml("p", "/a/{cwd}", &[])], "a").is_err());
        // non-{cwd} template in args
        assert!(super::build_mcp_specs(&[mcp_toml("p", "/a", &["{repo}"])], "a").is_err());
        // non-bare-key name (dot would break the `-c mcp_servers.<name>` path)
        assert!(super::build_mcp_specs(&[mcp_toml("p.x", "/a", &[])], "a").is_err());
        // empty name
        assert!(super::build_mcp_specs(&[mcp_toml("", "/a", &[])], "a").is_err());
    }

    #[test]
    fn build_mcp_specs_rejects_direct_bridge_loopback_and_reserved_depth_env() {
        let direct = mcp_toml(
            "bridge",
            "/opt/a2a-bridge",
            &["mcp", "--config", "/tmp/bridge.toml"],
        );
        let err = super::build_mcp_specs(&[direct], "reviewer")
            .unwrap_err()
            .to_string();
        assert!(err.contains("managed-agent loopback"), "got: {err}");

        let windows_case = mcp_toml("bridge", r"C:\tools\A2A-BRIDGE.EXE", &["mcp"]);
        let err = super::build_mcp_specs(&[windows_case], "reviewer")
            .unwrap_err()
            .to_string();
        assert!(err.contains("managed-agent loopback"), "got: {err}");

        let mut reserved = mcp_toml("wrapped", "/opt/wrapper", &[]);
        reserved.env.push(super::EnvToml {
            name: "a2a_bridge_mcp_call_depth".into(),
            value: Some("0".into()),
            value_from_env: None,
        });
        let err = super::build_mcp_specs(&[reserved], "reviewer")
            .unwrap_err()
            .to_string();
        assert!(err.contains("reserved"), "got: {err}");

        assert!(
            super::build_mcp_specs(&[mcp_toml("prism", "/opt/prism", &[])], "reviewer").is_ok(),
            "ordinary MCP servers remain valid"
        );
    }

    #[test]
    fn is_toml_bare_key_rules() {
        assert!(super::is_toml_bare_key("prism"));
        assert!(super::is_toml_bare_key("a-b_9"));
        assert!(!super::is_toml_bare_key(""));
        assert!(!super::is_toml_bare_key("a.b"));
        assert!(!super::is_toml_bare_key("a b"));
    }

    #[test]
    fn kiro_native_mcp_with_sandbox_is_rejected_host_only() {
        // A containerized kiro (sandbox) + MCP servers -> host-only error (the bridge writes
        // ~/.kiro/agents on the host, which a container can't read).
        let toml = "default=\"k\"\nallowed_cwd_root=\"/work\"\n[[agents]]\nid=\"k\"\ncmd=\"kiro-cli\"\n\
                    [agents.sandbox]\nimage=\"img\"\nmount=\"/work\"\naccess=\"ro\"\negress=\"open\"\n\
                    [[agents.mcp]]\nname=\"prism\"\ncommand=\"/p\"\nargs=[\"--repo\",\"{cwd}\"]\n[server]\n";
        let cfg = super::RegistryConfig::parse(toml).expect("parses");
        let err = cfg.into_snapshot().unwrap_err();
        assert!(format!("{err:?}").contains("host-only"), "got: {err:?}");
    }

    #[test]
    fn kiro_native_mcp_host_run_is_accepted() {
        // Same kiro + MCP but NO sandbox (host-run) -> accepted, delivery resolved to KiroNative.
        let toml = "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"kiro-cli\"\n\
                    [[agents.mcp]]\nname=\"prism\"\ncommand=\"/p\"\nargs=[\"--repo\",\"{cwd}\"]\n[server]\n";
        let snap = super::RegistryConfig::parse(toml)
            .expect("parses")
            .into_snapshot()
            .expect("host kiro + mcp is valid");
        let k = snap.entries.iter().find(|e| e.id.as_str() == "k").unwrap();
        assert_eq!(k.mcp_delivery, bridge_core::mcp::McpDelivery::KiroNative);
        assert_eq!(k.mcp.len(), 1);
    }

    // ---- [merge] config (ADR-0027) ----

    #[test]
    fn merge_config_validation() {
        // both identity halves -> Some
        let raw = "default = \"x\"\nallowed_cwd_root = \"/x\"\n[server]\n[merge]\ntarget_ref = \"main\"\n\
                   author_name = \"Op\"\nauthor_email = \"op@x.com\"\n";
        let cfg = super::RegistryConfig::parse(raw).unwrap();
        let m = cfg.merge.as_ref().unwrap().to_config().unwrap();
        assert_eq!(m.target_ref.as_deref(), Some("main"));
        assert_eq!(m.author.as_ref().unwrap().email, "op@x.com");

        // half identity -> error
        let half = "default = \"x\"\n[server]\n[merge]\nauthor_name = \"Op\"\n";
        assert!(super::RegistryConfig::parse(half)
            .unwrap()
            .merge
            .as_ref()
            .unwrap()
            .to_config()
            .is_err());

        // empty target_ref -> error
        let empty = "default = \"x\"\n[server]\n[merge]\ntarget_ref = \"\"\n";
        assert!(super::RegistryConfig::parse(empty)
            .unwrap()
            .merge
            .as_ref()
            .unwrap()
            .to_config()
            .is_err());

        // absent [merge] -> None
        let none = "default = \"x\"\nallowed_cwd_root = \"/x\"\n[server]\n";
        assert!(super::RegistryConfig::parse(none).unwrap().merge.is_none());
    }

    #[test]
    fn batch_config_parses_and_rejects_zero() {
        fn batch_cfg(batch: &str) -> Result<Option<BatchConfig>, ConfigError> {
            let raw = format!("default = \"x\"\n[server]\naddr = \"127.0.0.1:8080\"\n{batch}");
            RegistryConfig::parse(&raw).unwrap().batch_config()
        }

        let b = batch_cfg("[batch]\nmax_concurrent = 6\ndefault_concurrency = 4\n")
            .unwrap()
            .unwrap();
        assert_eq!(
            b,
            BatchConfig {
                max_concurrent: 6,
                default_concurrency: 4,
            }
        );

        assert!(batch_cfg("[batch]\nmax_concurrent = 0\ndefault_concurrency = 4\n").is_err());

        let omitted = batch_cfg("[batch]\nmax_concurrent = 5\n").unwrap().unwrap();
        assert_eq!(
            omitted,
            BatchConfig {
                max_concurrent: 5,
                default_concurrency: 5,
            }
        );

        let clamped = batch_cfg("[batch]\nmax_concurrent = 3\ndefault_concurrency = 9\n")
            .unwrap()
            .unwrap();
        assert_eq!(
            clamped,
            BatchConfig {
                max_concurrent: 3,
                default_concurrency: 3,
            }
        );

        assert!(batch_cfg("[batch]\nmax_concurrent = 3\ndefault_concurrency = 0\n").is_err());
    }

    // ---- [review] slice + threshold fields (Task 5) ----

    #[test]
    fn review_toml_parses_slice_and_thresholds_with_defaults() {
        let t: ReviewToml = toml::from_str("workflow = \"implement-review\"").unwrap();
        let c = t.to_config().unwrap();
        assert_eq!(c.light_max_lines, 15);
        assert_eq!(c.light_max_files, 2);
        assert_eq!(c.thorough_min_lines, 150);
        assert_eq!(c.thorough_min_files, 6);
        assert_eq!(c.default_depth, crate::review::Depth::Auto);
        assert!(c.slice_cmd.to_string_lossy().ends_with("prism"));
    }

    #[test]
    fn review_toml_rejects_unordered_bands() {
        let t: ReviewToml =
            toml::from_str("workflow=\"r\"\nlight_max_lines=200\nthorough_min_lines=100").unwrap();
        assert!(t.to_config().is_err());
    }

    #[test]
    fn review_toml_rejects_bogus_default_depth() {
        let t: ReviewToml = toml::from_str("workflow=\"r\"\ndefault_depth=\"bogus\"").unwrap();
        assert!(t.to_config().is_err());
    }

    #[test]
    fn review_toml_rejects_zero_thresholds() {
        let t: ReviewToml = toml::from_str("workflow=\"r\"\nlight_max_lines=0").unwrap();
        assert!(t.to_config().is_err());
    }

    #[test]
    fn review_toml_rejects_zero_slice_bounds() {
        let t: ReviewToml = toml::from_str("workflow=\"r\"\nslice_timeout_secs=0").unwrap();
        assert!(t.to_config().is_err());
        let t2: ReviewToml = toml::from_str("workflow=\"r\"\nslice_max_bytes=0").unwrap();
        assert!(t2.to_config().is_err());
    }

    #[test]
    fn review_toml_explicit_values_round_trip() {
        // Guards against `to_config` hard-coding a default instead of reading `self.<field>`.
        let t: ReviewToml = toml::from_str(
            "workflow=\"r\"\nslice_timeout_secs=30\nslice_max_bytes=4096\nlight_max_lines=100\nlight_max_files=9\nthorough_min_lines=250\nthorough_min_files=12\ndefault_depth=\"thorough\"",
        )
        .unwrap();
        let c = t.to_config().unwrap();
        assert_eq!(c.slice_timeout, std::time::Duration::from_secs(30));
        assert_eq!(c.slice_max_bytes, 4096);
        assert_eq!(c.light_max_lines, 100);
        assert_eq!(c.light_max_files, 9);
        assert_eq!(c.thorough_min_lines, 250);
        assert_eq!(c.thorough_min_files, 12);
        assert_eq!(
            c.default_depth,
            crate::review::Depth::Forced(crate::review::Tier::Thorough)
        );
    }

    #[test]
    fn review_slice_cmd_tilde_actually_expands() {
        // `ends_with("prism")` alone would pass even if expansion were a no-op; assert the real expansion.
        // Read the ambient $HOME (don't mutate global env — that races parallel tests).
        assert_eq!(super::shellexpand_tilde("/abs/prism"), "/abs/prism"); // non-tilde passes through
        if let Ok(home) = std::env::var("HOME") {
            let t: ReviewToml =
                toml::from_str("workflow=\"r\"\nslice_cmd=\"~/bin/prism\"").unwrap();
            let c = t.to_config().unwrap();
            assert_eq!(
                c.slice_cmd,
                std::path::PathBuf::from(format!("{home}/bin/prism"))
            );
        }
    }
}
