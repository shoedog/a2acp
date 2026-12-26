use crate::*;

/// The review prompt files embedded in the binary so `init` is self-contained
/// (no bridge repo needed at runtime). `(relative-output-path, contents)`.
pub(crate) const INIT_PROMPTS: &[(&str, &str)] = &[
    (
        "prompts/review-sol-risk.md",
        include_str!("../../../../prompts/review-sol-risk.md"),
    ),
    (
        "prompts/review-implement.md",
        include_str!("../../../../prompts/review-implement.md"),
    ),
    (
        "prompts/review-implement-synth.md",
        include_str!("../../../../prompts/review-implement-synth.md"),
    ),
    (
        "prompts/review-correctness.md",
        include_str!("../../../../prompts/review-correctness.md"),
    ),
    (
        "prompts/review-architecture.md",
        include_str!("../../../../prompts/review-architecture.md"),
    ),
    (
        "prompts/review-synth.md",
        include_str!("../../../../prompts/review-synth.md"),
    ),
    (
        "prompts/spec-review-rigor.md",
        include_str!("../../../../prompts/spec-review-rigor.md"),
    ),
    (
        "prompts/spec-review-soundness.md",
        include_str!("../../../../prompts/spec-review-soundness.md"),
    ),
    (
        "prompts/spec-review-synth.md",
        include_str!("../../../../prompts/spec-review-synth.md"),
    ),
    (
        "prompts/plan-review-exec.md",
        include_str!("../../../../prompts/plan-review-exec.md"),
    ),
    (
        "prompts/plan-review-coverage.md",
        include_str!("../../../../prompts/plan-review-coverage.md"),
    ),
    (
        "prompts/plan-review-synth.md",
        include_str!("../../../../prompts/plan-review-synth.md"),
    ),
    (
        "prompts/design-executability.md",
        include_str!("../../../../prompts/design-executability.md"),
    ),
    (
        "prompts/design-structure.md",
        include_str!("../../../../prompts/design-structure.md"),
    ),
    (
        "prompts/design-synth.md",
        include_str!("../../../../prompts/design-synth.md"),
    ),
];

pub(crate) const INIT_README: &str = include_str!("../init-readme-template.md");

/// The agents `init` knows how to scaffold. `acp_cmd` is `Some` for process
/// (ACP) agents — those go into `allowed_cmds`; `None` for the non-process `api` agent.
pub(crate) fn known_init_agents() -> [(&'static str, Option<&'static str>); 5] {
    [
        ("kiro", Some("kiro-cli")),
        ("antigravity", Some("agy")),
        ("codex", Some("codex-acp")),
        ("claude", Some("claude-agent-acp")),
        ("api", None),
    ]
}

/// A TOML `[[agents]]` fragment for one known agent. The default Codex reviewer is
/// deliberately pinned to Sol/xhigh/read-only; the other fragments retain their
/// provider-appropriate defaults.
pub(crate) fn agent_fragment(name: &str) -> &'static str {
    match name {
        "antigravity" => r#"
# Sign in with agy before starting the bridge. Reuse the CLI profile and defaults.
[[agents]]
id = "antigravity"
cmd = "agy"
args = ["acp"]
pre_authenticated = true
"#,
        "kiro" => {
            "\n# kiro: local default (kiro-cli acp). Sign in with kiro-cli login if needed. ACP SDK 1.x can discover Kiro's\n# native model list, but cannot apply Kiro model pins unless the catalog marks\n# the agent `model_configurable: true`; leave model unpinned by default.\n[[agents]]\nid   = \"kiro\"\ncmd  = \"kiro-cli\"\nargs = [\"acp\"]\n"
        }
        "codex" => {
            "\n# codex: default code reviews use Sol/xhigh with a hard read-only sandbox. Run `codex login`\n# first; the existing login is ambient, so the bridge must not restart browser auth.\n[[agents]]\nid    = \"codex\"\ncmd   = \"codex-acp\"\npre_authenticated = true\nmodel = \"gpt-5.6-sol\"\neffort = \"xhigh\"\nmode = \"read-only\"\nargs = [\"-c\", \"sandbox_mode=\\\"read-only\\\"\", \"-c\", \"approval_policy=\\\"never\\\"\"]\n"
        }
        "claude" => {
            "\n# claude: subscription. `model` is validated against the advertised values and\n# applied. Fable ids are blocked by this bridge; use another advertised model.\n[[agents]]\nid    = \"claude\"\ncmd   = \"claude-agent-acp\"\nmodel = \"sonnet\"\n"
        }
        "api" => {
            "\n# api: OpenAI-compatible non-process backend. `api_key_env` is the NAME of an\n# env var holding the token (never the secret itself). Effort is not applied for api.\n[[agents]]\nid          = \"api\"\nkind        = \"api\"\nbase_url    = \"https://api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\nmodel       = \"gpt-4o-mini\"\n"
        }
        _ => "",
    }
}

/// The review workflows and their named prompt registry entries for `init` output.
/// All reference both `codex` and `claude`, so they're only emitted when both
/// are selected (else `load_workflows` would fail on a missing agent at boot).
pub(crate) const INIT_WORKFLOWS: &str = r#"
[[prompts]]
id = "review-sol-risk"
file = "prompts/review-sol-risk.md"
description = "single Sol review with real-world risk and repair triage"

[[prompts]]
id = "review-correctness"
file = "prompts/review-correctness.md"
description = "code-review correctness lens"

[[prompts]]
id = "review-architecture"
file = "prompts/review-architecture.md"
description = "code-review architecture lens"

[[prompts]]
id = "review-synth"
file = "prompts/review-synth.md"
description = "code-review synthesis prompt"

[[prompts]]
id = "review-implement"
file = "prompts/review-implement.md"
description = "shared implement-review prompt"

[[prompts]]
id = "review-implement-synth"
file = "prompts/review-implement-synth.md"
description = "implement-review synthesis prompt"

[[prompts]]
id = "spec-review-rigor"
file = "prompts/spec-review-rigor.md"
description = "spec-review rigor lens"

[[prompts]]
id = "spec-review-soundness"
file = "prompts/spec-review-soundness.md"
description = "spec-review soundness lens"

[[prompts]]
id = "spec-review-synth"
file = "prompts/spec-review-synth.md"
description = "spec-review synthesis prompt"

[[prompts]]
id = "plan-review-exec"
file = "prompts/plan-review-exec.md"
description = "plan-review executability lens"

[[prompts]]
id = "plan-review-coverage"
file = "prompts/plan-review-coverage.md"
description = "plan-review coverage lens"

[[prompts]]
id = "plan-review-synth"
file = "prompts/plan-review-synth.md"
description = "plan-review synthesis prompt"

[[prompts]]
id = "design-executability"
file = "prompts/design-executability.md"
description = "design executability lens"

[[prompts]]
id = "design-structure"
file = "prompts/design-structure.md"
description = "design structure lens"

[[prompts]]
id = "design-synth"
file = "prompts/design-synth.md"
description = "design synthesis prompt"

# ── Default code review: one Sol/xhigh pass with post-review risk/cost triage ──
[[workflows]]
id = "code-review"
review = true
[[workflows.nodes]]
id = "review"
agent = "codex"
prompt = "review-sol-risk"
inputs = []

# ── implement-review: the same one-turn Sol/xhigh risk-triaged review ──
[[workflows]]
id = "implement-review"
review = true
[[workflows.nodes]]
id = "review"
agent = "codex"
prompt = "review-sol-risk"
inputs = []

[[workflows]]
id = "spec-review"
review = true
[[workflows.nodes]]
id = "rigor"
agent = "codex"
prompt = "spec-review-rigor"
inputs = []
[[workflows.nodes]]
id = "soundness"
agent = "claude"
prompt = "spec-review-soundness"
inputs = []
[[workflows.nodes]]
id = "synth"
agent = "claude"
prompt = "spec-review-synth"
inputs = ["rigor", "soundness"]

[[workflows]]
id = "plan-review"
review = true
[[workflows.nodes]]
id = "exec"
agent = "codex"
prompt = "plan-review-exec"
inputs = []
[[workflows.nodes]]
id = "coverage"
agent = "claude"
prompt = "plan-review-coverage"
inputs = []
[[workflows.nodes]]
id = "synth"
agent = "claude"
prompt = "plan-review-synth"
inputs = ["exec", "coverage"]

# design: two clean-room architect lenses (firewalled via inputs=[]) + synth.
[[workflows]]
id = "design"
[[workflows.nodes]]
id = "executability"
agent = "codex"
prompt = "design-executability"
inputs = []
[[workflows.nodes]]
id = "structure"
agent = "claude"
prompt = "design-structure"
inputs = []
[[workflows.nodes]]
id = "synth"
agent = "claude"
prompt = "design-synth"
inputs = ["executability", "structure"]
"#;

/// Build the `a2a-bridge.toml` contents for the selected agents.
/// `default` is `--default` if given, else `kiro` if selected, else the first
/// selected agent (so the generated default is always a real entry).
pub(crate) fn build_init_config(
    selected: &[String],
    default_override: Option<&str>,
) -> Result<String, BoxError> {
    let known = known_init_agents();
    let default_agent = match default_override {
        Some(d) => {
            if !selected.iter().any(|a| a == d) {
                return Err(format!("init: --default {d:?} is not among --agents").into());
            }
            d.to_string()
        }
        None if selected.iter().any(|a| a == "kiro") => "kiro".to_string(),
        None => selected[0].clone(),
    };
    let allowed: Vec<String> = selected
        .iter()
        .filter_map(|a| known.iter().find(|(n, _)| n == a).and_then(|(_, c)| *c))
        .map(|c| format!("\"{c}\""))
        .collect();

    let mut out = String::new();
    out.push_str("# Generated by `a2a-bridge init`. See README-a2a-bridge.md.\n");
    out.push_str(&format!("default = \"{default_agent}\"\n\n"));
    out.push_str(&format!(
        "[registry]\nallowed_cmds = [{}]\n\n",
        allowed.join(", ")
    ));
    out.push_str("[store]\npath = \".a2a-bridge/tasks.sqlite\"\nresume_attempt_cap = 3\n\n");
    out.push_str("[server]\naddr = \"127.0.0.1:8080\"\n");
    out.push_str(
        "# Retire an agent's idle shared adapter process (and its MCP children) after N s; 0 = never.\n\
         # adapter_idle_ttl_secs = 300\n",
    );
    for a in selected {
        out.push_str(agent_fragment(a));
    }
    // Workflows reference codex AND claude; emit only when both are present.
    if selected.iter().any(|a| a == "codex") && selected.iter().any(|a| a == "claude") {
        out.push_str(INIT_WORKFLOWS);
    }
    Ok(out)
}

pub(crate) const INIT_USAGE: &str = "\
usage: a2a-bridge init [--dir <path>] [--agents <csv>] [--default <id>] [--force]

Scaffold a working a2a-bridge.toml + prompts/*.md + README-a2a-bridge.md + a .a2a-bridge/ store
dir into --dir (default: .). The ONLY thing that writes an a2a-bridge.toml — `serve`/`mcp`
now hard-error on a missing config instead of auto-writing one.
  --dir <path>    destination directory (default: .)
  --agents <csv>  comma-separated agent ids (default: kiro,codex,claude,api)
                  add antigravity to use an existing agy login over ACP
  --default <id>  override the top-level default agent (must be among --agents)
  --force         overwrite existing managed files (refuses by default)";

/// `a2a-bridge init [--dir <path>] [--agents <csv>] [--default <id>] [--force]`
pub(crate) fn init_cmd(args: &[String]) -> Result<(), BoxError> {
    let dir = PathBuf::from(flag(args, "--dir").unwrap_or("."));
    let agents_csv = flag(args, "--agents")
        .unwrap_or("kiro,codex,claude,api")
        .to_string();
    let default_override = flag(args, "--default");
    let force = args.iter().any(|a| a == "--force");

    let known = known_init_agents();
    let selected: Vec<String> = agents_csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if selected.is_empty() {
        return Err("init: --agents must list at least one agent".into());
    }
    for a in &selected {
        if !known.iter().any(|(n, _)| n == a) {
            return Err(format!(
                "init: unknown agent {a:?} (known: kiro, codex, claude, api, antigravity)"
            )
            .into());
        }
    }

    let config = build_init_config(&selected, default_override)?;

    // Assemble the managed file set: config + README + the 9 prompts.
    let mut files: Vec<(PathBuf, String)> = vec![
        (dir.join("a2a-bridge.toml"), config),
        (dir.join("README-a2a-bridge.md"), INIT_README.to_string()),
    ];
    for (rel, contents) in INIT_PROMPTS {
        files.push((dir.join(rel), contents.to_string()));
    }

    // Clobber guard: refuse if any managed file exists, unless --force.
    if !force {
        let existing: Vec<String> = files
            .iter()
            .filter(|(p, _)| p.exists())
            .map(|(p, _)| p.display().to_string())
            .collect();
        if !existing.is_empty() {
            return Err(format!(
                "init: refusing to overwrite existing files (use --force):\n  {}",
                existing.join("\n  ")
            )
            .into());
        }
    }

    // Write everything (creating parent dirs); never touch unknown files.
    std::fs::create_dir_all(dir.join("prompts"))?;
    std::fs::create_dir_all(dir.join(".a2a-bridge"))?;
    for (path, contents) in &files {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
    }

    println!(
        "Initialized a2a-bridge config in {} ({} agent{}: {}).",
        dir.display(),
        selected.len(),
        if selected.len() == 1 { "" } else { "s" },
        selected.join(", ")
    );
    let cfg_path = dir.join("a2a-bridge.toml").display().to_string();
    println!("Serve:         a2a-bridge serve --config {cfg_path}");
    println!(
        "Run a workflow: a2a-bridge run-workflow code-review --input <file> --session-cwd <repo> --config {cfg_path}"
    );
    println!(
        "More:          a2a-bridge help  (and `a2a-bridge <subcommand> --help`); quickstart in AGENTS.md"
    );
    Ok(())
}
