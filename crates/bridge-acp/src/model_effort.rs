//! Pure capability-driven resolution of model and effort against advertised config options.

use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory as Cat,
    SessionConfigSelectOptions,
};
use bridge_core::catalog::{is_blocked_model_id, AgentCaps};
use bridge_core::domain::Effort;

/// Static shorthand to advertised-id map, applied before validation.
pub const MODEL_ALIASES: &[(&str, &str)] = &[("opus", "default"), ("gpt-5-6-sol", "gpt-5.6-sol")];

const CLAUDE_FAMILIES: &[&str] = &["opus", "sonnet", "fable", "haiku"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelectOption {
    pub value: String,
    pub name: String,
}

fn split_context_suffix(id: &str) -> (&str, &str) {
    if let Some(without_close) = id.strip_suffix(']') {
        if let Some((base, suffix)) = without_close.rsplit_once('[') {
            if let Some(digits) = suffix.strip_suffix(['m', 'M']) {
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    return (base, &id[base.len()..]);
                }
            }
        }
    }
    (id, "")
}

fn parse_major_minor(token: &str, allow_hyphen: bool) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    if token.bytes().all(|b| b.is_ascii_digit()) {
        return Some(token.to_string());
    }
    let sep = if token.contains('.') {
        '.'
    } else if allow_hyphen && token.contains('-') {
        '-'
    } else {
        return None;
    };
    let (major, minor) = token.split_once(sep)?;
    if !major.is_empty()
        && !minor.is_empty()
        && major.bytes().all(|b| b.is_ascii_digit())
        && minor.bytes().all(|b| b.is_ascii_digit())
    {
        Some(format!("{major}-{minor}"))
    } else {
        None
    }
}

/// Derive an explicit versioned Claude model ID (e.g. `claude-opus-5-6`, `claude-sonnet-5-6`,
/// `claude-fable-5-2`) when an adapter advertises an unversioned Claude family alias (`opus`,
/// `sonnet`, `fable`, `haiku`, optionally with a context suffix like `[1m]`) whose display `name`
/// carries the concrete version (e.g. `"Opus 5.6"`, `"Sonnet 5.6"`, `"Fable 5.2"`).
pub fn derive_versioned_claude_id(value: &str, name: &str) -> Option<String> {
    let (base_value, context_suffix) = split_context_suffix(value);
    let family = base_value.to_ascii_lowercase();
    if !CLAUDE_FAMILIES.contains(&family.as_str()) {
        return None;
    }

    let trimmed = name.trim();
    let without_claude = trimmed
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("claude "))
        .map_or(trimmed, |_| trimmed[7..].trim_start());
    let mut parts = without_claude.split_whitespace();
    let name_family = parts.next()?;
    if !name_family.eq_ignore_ascii_case(&family) {
        return None;
    }
    let version = parse_major_minor(parts.next()?, false)?;
    Some(format!("claude-{family}-{version}{context_suffix}"))
}

/// Normalize shorthand or dot-versioned Claude model spellings (e.g. `opus-5.6`, `sonnet-5.6`,
/// `fable-5.2`, `opus-5.5`, `sonnet-5.5`, `claude-opus-5.6`) to the canonical hyphenated ID
/// (`claude-opus-5-6`, `claude-sonnet-5-6`, `claude-fable-5-2`, `claude-opus-5-5`, etc.).
/// Returns `None` when `want` is not a Claude family+version spelling or is already canonical.
pub fn normalize_claude_shorthand(want: &str) -> Option<String> {
    let (base, context_suffix) = split_context_suffix(want);
    let stripped = base
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("claude-"))
        .map_or(base, |_| &base[7..]);
    let (family_raw, version_raw) = stripped.split_once('-')?;
    let family = family_raw.to_ascii_lowercase();
    if !CLAUDE_FAMILIES.contains(&family.as_str()) {
        return None;
    }
    let version = parse_major_minor(version_raw, true)?;
    let canonical = format!("claude-{family}-{version}{context_suffix}");
    (canonical != want).then_some(canonical)
}

pub fn apply_alias(want: &str) -> &str {
    MODEL_ALIASES
        .iter()
        .find(|(alias, _)| *alias == want)
        .map(|(_, value)| *value)
        .unwrap_or(want)
}

pub fn is_blocked_model(model: &str) -> bool {
    let mapped = apply_alias(model);
    is_blocked_model_id(model) || is_blocked_model_id(mapped)
}

fn allowed_model_values(values: &[String]) -> Vec<String> {
    values
        .iter()
        .filter(|value| !is_blocked_model(value))
        .cloned()
        .collect()
}

fn exposed_model_values(options: &[ModelSelectOption]) -> Vec<String> {
    let raw_allowed: Vec<&str> = options
        .iter()
        .map(|opt| opt.value.as_str())
        .filter(|value| !is_blocked_model(value))
        .collect();
    let mut out = Vec::with_capacity(raw_allowed.len());
    for opt in options {
        if is_blocked_model(&opt.value) {
            continue;
        }
        if !out.iter().any(|existing| existing == &opt.value) {
            out.push(opt.value.clone());
        }
        if let Some(derived) = derive_versioned_claude_id(&opt.value, &opt.name) {
            if !is_blocked_model(&derived)
                && !raw_allowed.iter().any(|raw| *raw == derived)
                && !out.iter().any(|existing| existing == &derived)
            {
                out.push(derived);
            }
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum ModelDecision {
    Default,
    Apply(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ModelNotAdvertised {
    pub want: String,
    pub valid: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ModelResolutionError {
    Blocked { want: String, valid: Vec<String> },
    NotAdvertised(ModelNotAdvertised),
}

/// `want == None` leaves the agent default. Otherwise: prefer the RAW id when the agent
/// advertises it directly, then fall back to Claude shorthand normalization and the alias map.
/// The raw-first order matters because the advertised id is adapter-version-dependent for
/// non-blocked models. Blocked models fail before validation even if an agent advertises them.
#[cfg(test)]
pub fn resolve_model(
    want: Option<&str>,
    values: &[String],
) -> Result<ModelDecision, ModelResolutionError> {
    let Some(raw) = want else {
        return Ok(ModelDecision::Default);
    };
    let valid = allowed_model_values(values);
    if is_blocked_model(raw) {
        return Err(ModelResolutionError::Blocked {
            want: raw.to_string(),
            valid,
        });
    }
    if valid.iter().any(|value| value == raw) {
        return Ok(ModelDecision::Apply(raw.to_string()));
    }
    if let Some(canonical) = normalize_claude_shorthand(raw) {
        if valid.iter().any(|value| value == &canonical) {
            return Ok(ModelDecision::Apply(canonical));
        }
    }
    let mapped = apply_alias(raw);
    if valid.iter().any(|value| value == mapped) {
        Ok(ModelDecision::Apply(mapped.to_string()))
    } else {
        Err(ModelResolutionError::NotAdvertised(ModelNotAdvertised {
            want: raw.to_string(),
            valid,
        }))
    }
}

/// Resolve a requested model against ACP `configOptions` select entries (carrying both `value`
/// and display `name`). Accepts exact advertised values, derived versioned Claude IDs
/// (`claude-opus-5-6` → `opus`), shorthand/dot-versioned Claude spellings (`opus-5.6` → `opus`,
/// `opus-5.5` → `claude-opus-5-5`), and static `MODEL_ALIASES`, always returning the adapter's
/// underlying `option.value` for `session/set_config_option`.
pub fn resolve_model_options(
    want: Option<&str>,
    options: &[ModelSelectOption],
) -> Result<ModelDecision, ModelResolutionError> {
    let Some(raw) = want else {
        return Ok(ModelDecision::Default);
    };
    let valid = exposed_model_values(options);
    if is_blocked_model(raw) {
        return Err(ModelResolutionError::Blocked {
            want: raw.to_string(),
            valid,
        });
    }
    let allowed: Vec<&ModelSelectOption> = options
        .iter()
        .filter(|opt| !is_blocked_model(&opt.value))
        .collect();

    if allowed.iter().any(|opt| opt.value == raw) {
        return Ok(ModelDecision::Apply(raw.to_string()));
    }
    if let Some(opt) = allowed
        .iter()
        .find(|opt| derive_versioned_claude_id(&opt.value, &opt.name).as_deref() == Some(raw))
    {
        return Ok(ModelDecision::Apply(opt.value.clone()));
    }
    if let Some(canonical) = normalize_claude_shorthand(raw) {
        if allowed.iter().any(|opt| opt.value == canonical) {
            return Ok(ModelDecision::Apply(canonical));
        }
        if let Some(opt) = allowed.iter().find(|opt| {
            derive_versioned_claude_id(&opt.value, &opt.name).as_deref() == Some(canonical.as_str())
        }) {
            return Ok(ModelDecision::Apply(opt.value.clone()));
        }
    }
    let mapped = apply_alias(raw);
    if allowed.iter().any(|opt| opt.value == mapped) {
        Ok(ModelDecision::Apply(mapped.to_string()))
    } else {
        Err(ModelResolutionError::NotAdvertised(ModelNotAdvertised {
            want: raw.to_string(),
            valid,
        }))
    }
}

pub fn model_id_effort(id: &str) -> Option<&str> {
    if let Some(without_close) = id.strip_suffix(']') {
        if let Some((_, suffix)) = without_close.rsplit_once('[') {
            if rank(suffix).is_some() {
                return Some(suffix);
            }
        }
    }

    id.rsplit_once('/')
        .and_then(|(_, suffix)| rank(suffix).map(|_| suffix))
}

pub fn model_id_base(id: &str) -> &str {
    if let Some(without_close) = id.strip_suffix(']') {
        if let Some((base, suffix)) = without_close.rsplit_once('[') {
            if rank(suffix).is_some() {
                return base;
            }
        }
    }

    if let Some((base, suffix)) = id.rsplit_once('/') {
        if rank(suffix).is_some() {
            return base;
        }
    }

    id
}

fn find_model_for_base_and_effort(valid: &[String], base: &str, effort: &str) -> Option<String> {
    valid
        .iter()
        .find(|value| model_id_base(value) == base && model_id_effort(value) == Some(effort))
        .cloned()
}

fn base_has_effort_variants(valid: &[String], base: &str) -> bool {
    valid
        .iter()
        .any(|value| model_id_base(value) == base && model_id_effort(value).is_some())
}

fn preferred_model_for_base(valid: &[String], current: &str, base: &str) -> Option<String> {
    if valid.iter().any(|value| value == base) {
        return Some(base.to_string());
    }

    if model_id_base(current) == base && valid.iter().any(|value| value == current) {
        return Some(current.to_string());
    }

    find_model_for_base_and_effort(valid, base, "medium").or_else(|| {
        valid
            .iter()
            .find(|value| model_id_base(value) == base)
            .cloned()
    })
}

fn model_effort_want(want: Option<&str>, effort: Option<Effort>, current: &str) -> String {
    match (want, effort) {
        (Some(model), Some(effort)) => {
            format!("{} with effort {}", model, effort_level_name(effort))
        }
        (Some(model), None) => model.to_string(),
        (None, Some(effort)) => {
            format!(
                "current model {current} with effort {}",
                effort_level_name(effort)
            )
        }
        (None, None) => current.to_string(),
    }
}

/// Resolve a model pin against ACP `models.availableModels`.
///
/// Some agents encode reasoning effort directly in `modelId`
/// (`gpt-5.6-sol[xhigh]` or `gpt-5.5/xhigh`). In that surface, a requested
/// effort is part of model selection: it must match an advertised `modelId`
/// rather than falling through to the separate config-option effort walk-down.
pub fn resolve_model_state(
    want: Option<&str>,
    effort: Option<Effort>,
    current: &str,
    values: &[String],
) -> Result<ModelDecision, ModelResolutionError> {
    if want.is_none() && effort.is_none() {
        return Ok(ModelDecision::Default);
    }

    let valid = allowed_model_values(values);
    if let Some(raw) = want {
        if is_blocked_model(raw) {
            return Err(ModelResolutionError::Blocked {
                want: raw.to_string(),
                valid,
            });
        }
    }

    if let Some(raw) = want {
        let mut candidates: Vec<String> = vec![raw.to_string()];
        if let Some(canonical) = normalize_claude_shorthand(raw) {
            if !candidates.iter().any(|c| c == &canonical) {
                candidates.push(canonical);
            }
        }
        let mapped = apply_alias(raw);
        if !candidates.iter().any(|c| c == mapped) {
            candidates.push(mapped.to_string());
        }

        for candidate in &candidates {
            let candidate = candidate.as_str();
            if effort.is_none() && valid.iter().any(|value| value == candidate) {
                return Ok(ModelDecision::Apply(candidate.to_string()));
            }

            let base = model_id_base(candidate);
            if let Some(effort) = effort {
                if let Some(selected) =
                    find_model_for_base_and_effort(&valid, base, effort_level_name(effort))
                {
                    return Ok(ModelDecision::Apply(selected));
                }
                if valid.iter().any(|value| value == candidate)
                    && !base_has_effort_variants(&valid, base)
                {
                    return Ok(ModelDecision::Apply(candidate.to_string()));
                }
            } else if let Some(selected) = preferred_model_for_base(&valid, current, base) {
                return Ok(ModelDecision::Apply(selected));
            }
        }
    } else if let Some(effort) = effort {
        let base = model_id_base(current);
        if let Some(selected) =
            find_model_for_base_and_effort(&valid, base, effort_level_name(effort))
        {
            return Ok(ModelDecision::Apply(selected));
        }
        if !base_has_effort_variants(&valid, base) {
            return Ok(ModelDecision::Default);
        }
    }

    Err(ModelResolutionError::NotAdvertised(ModelNotAdvertised {
        want: model_effort_want(want, effort, current),
        valid,
    }))
}

fn select_options(sel_options: &SessionConfigSelectOptions) -> Vec<ModelSelectOption> {
    match sel_options {
        SessionConfigSelectOptions::Ungrouped(options) => options
            .iter()
            .map(|option| ModelSelectOption {
                value: option.value.0.to_string(),
                name: option.name.clone(),
            })
            .collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| {
                group.options.iter().map(|option| ModelSelectOption {
                    value: option.value.0.to_string(),
                    name: option.name.clone(),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn select_values(sel_options: &SessionConfigSelectOptions) -> Vec<String> {
    select_options(sel_options)
        .into_iter()
        .map(|option| option.value)
        .collect()
}

fn matches_category_or_id(opt: &SessionConfigOption, cat: Cat, ids: &[&str]) -> bool {
    match &opt.category {
        Some(category) if category == &cat => true,
        None | Some(Cat::Other(_)) => ids.iter().any(|id| *id == &*opt.id.0),
        _ => false,
    }
}

/// Returns `(config_id, current_value, values)` for the first matching Select option.
fn find_select(
    opts: &[SessionConfigOption],
    cat: Cat,
    ids: &[&str],
) -> Option<(String, String, Vec<String>)> {
    opts.iter().find_map(|opt| {
        if !matches_category_or_id(opt, cat.clone(), ids) {
            return None;
        }
        match &opt.kind {
            SessionConfigKind::Select(select) => Some((
                opt.id.0.to_string(),
                select.current_value.0.to_string(),
                select_values(&select.options),
            )),
            _ => None,
        }
    })
}

pub fn model_options(
    opts: &[SessionConfigOption],
) -> Option<(String, String, Vec<ModelSelectOption>)> {
    opts.iter().find_map(|opt| {
        if !matches_category_or_id(opt, Cat::Model, &["model"]) {
            return None;
        }
        match &opt.kind {
            SessionConfigKind::Select(select) => Some((
                opt.id.0.to_string(),
                select.current_value.0.to_string(),
                select_options(&select.options),
            )),
            _ => None,
        }
    })
}

pub fn model_values(opts: &[SessionConfigOption]) -> Option<(String, String, Vec<String>)> {
    model_options(opts).map(|(id, current, options)| {
        let values = exposed_model_values(&options);
        (id, current, values)
    })
}

/// Returns `(config_id, current_value, values)` for the advertised mode select, if any.
/// Mirrors `model_values` against the `Mode` category (id `"mode"`).
pub fn mode_values(opts: &[SessionConfigOption]) -> Option<(String, String, Vec<String>)> {
    find_select(opts, Cat::Mode, &["mode"])
}

#[derive(Debug, PartialEq, Eq)]
pub struct AdvertisedEffort {
    pub config_id: String,
    pub levels: Vec<String>,
}

pub(crate) fn effort_current(opts: &[SessionConfigOption]) -> Option<String> {
    find_select(opts, Cat::ThoughtLevel, &["effort", "reasoning_effort"])
        .map(|(_, current, _)| current)
}

pub fn effort_opt(opts: &[SessionConfigOption]) -> Option<AdvertisedEffort> {
    find_select(opts, Cat::ThoughtLevel, &["effort", "reasoning_effort"]).map(
        |(config_id, _current, values)| AdvertisedEffort {
            config_id,
            levels: values
                .into_iter()
                .filter(|value| value != "default")
                .collect(),
        },
    )
}

/// Map advertised ACP `configOptions` (claude/codex) -> AgentCaps. effort_opt already
/// filters out the "default" pseudo-level (see effort_opt at model_effort.rs:128).
pub fn caps_from_config_options(opts: &[SessionConfigOption]) -> AgentCaps {
    let (current_model, models, model_configurable) = match model_values(opts) {
        Some((_, current, values)) if !values.is_empty() => {
            let current = (!is_blocked_model(&current)).then_some(current);
            (current, values, true)
        }
        None => (None, Vec::new(), false),
        Some(_) => (None, Vec::new(), false),
    };
    let effort_levels = effort_opt(opts).map(|e| e.levels).unwrap_or_default();
    let (current_mode, modes) = match mode_values(opts) {
        Some((_, current, values)) => (Some(current), values),
        None => (None, Vec::new()),
    };
    AgentCaps {
        current_model,
        models,
        model_configurable,
        effort_levels,
        modes,
        current_mode,
        fork: false,
    }
}

pub const EFFORT_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub fn is_model_effort_level(level: &str) -> bool {
    rank(level).is_some()
}

fn rank(level: &str) -> Option<usize> {
    EFFORT_ORDER
        .iter()
        .position(|candidate| *candidate == level)
}

pub fn effort_level_name(effort: Effort) -> &'static str {
    match effort {
        Effort::Minimal | Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum EffortDecision {
    Skip,
    Apply {
        config_id: String,
        level: String,
    },
    FellBack {
        config_id: String,
        from: String,
        to: String,
    },
    Unsupported {
        from: String,
    },
}

pub fn resolve_effort(want: Option<Effort>, adv: &AdvertisedEffort) -> EffortDecision {
    let Some(want) = want.map(effort_level_name) else {
        return EffortDecision::Skip;
    };
    if adv.levels.iter().any(|level| level == want) {
        return EffortDecision::Apply {
            config_id: adv.config_id.clone(),
            level: want.to_string(),
        };
    }

    let Some(want_rank) = rank(want) else {
        return EffortDecision::Unsupported {
            from: want.to_string(),
        };
    };
    let best = adv
        .levels
        .iter()
        .filter_map(|level| rank(level).map(|level_rank| (level_rank, level)))
        .filter(|(level_rank, _)| *level_rank <= want_rank)
        .max_by_key(|(level_rank, _)| *level_rank);

    match best {
        Some((_, to)) => EffortDecision::FellBack {
            config_id: adv.config_id.clone(),
            from: want.to_string(),
            to: to.clone(),
        },
        None => EffortDecision::Unsupported {
            from: want.to_string(),
        },
    }
}

/// Walk-down predicate: internal error plus an invalid/unsupported-value marker.
pub fn is_unsupported_effort_error(
    code: i64,
    message: &str,
    data: Option<&serde_json::Value>,
) -> bool {
    if code != -32603 {
        return false;
    }
    let mut text = message.to_ascii_lowercase();
    if let Some(data) = data {
        text.push(' ');
        text.push_str(&data.to_string().to_ascii_lowercase());
    }
    text.contains("invalid value")
        || text.contains("unsupported")
        || text.contains("unsupported-value")
        || text.contains("not support")
        || text.contains("model_not_found")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{SessionConfigSelectGroup, SessionConfigSelectOption};
    use serde_json::json;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn claude_values() -> Vec<String> {
        strings(&[
            "default",
            "claude-fable-5[1m]",
            "sonnet",
            "sonnet[1m]",
            "haiku",
        ])
    }

    fn options(values: &[&str]) -> Vec<SessionConfigSelectOption> {
        values
            .iter()
            .map(|value| SessionConfigSelectOption::new((*value).to_string(), (*value).to_string()))
            .collect()
    }

    fn select_opt(
        id: &str,
        category: Option<Cat>,
        current: &str,
        values: &[&str],
    ) -> SessionConfigOption {
        let opt = SessionConfigOption::select(
            id.to_string(),
            id.to_string(),
            current.to_string(),
            options(values),
        );
        match category {
            Some(category) => opt.category(category),
            None => opt,
        }
    }

    #[test]
    fn none_model_uses_default() {
        assert_eq!(
            resolve_model(None, &claude_values()).unwrap(),
            ModelDecision::Default
        );
    }

    #[test]
    fn advertised_model_is_applied() {
        assert_eq!(
            resolve_model(Some("haiku"), &claude_values()).unwrap(),
            ModelDecision::Apply("haiku".into())
        );
    }

    #[test]
    fn raw_advertised_fable_id_is_applied() {
        let values = strings(&["default", "fable", "sonnet", "sonnet[1m]", "haiku"]);
        assert_eq!(
            resolve_model(Some("fable"), &values).unwrap(),
            ModelDecision::Apply("fable".into())
        );
    }

    #[test]
    fn unadvertised_fable_errors_as_not_advertised() {
        let err = resolve_model(Some("fable"), &claude_values()).unwrap_err();
        assert_eq!(
            err,
            ModelResolutionError::NotAdvertised(ModelNotAdvertised {
                want: "fable".into(),
                valid: claude_values()
            })
        );
    }

    #[test]
    fn concrete_fable_model_is_applied() {
        assert_eq!(
            resolve_model(Some("claude-fable-5[1m]"), &claude_values()).unwrap(),
            ModelDecision::Apply("claude-fable-5[1m]".into())
        );
    }

    #[test]
    fn future_fable_family_model_is_applied() {
        let values = strings(&["default", "claude-fable-5.1[1m]", "sonnet"]);
        assert_eq!(
            resolve_model(Some("claude-fable-5.1[1m]"), &values).unwrap(),
            ModelDecision::Apply("claude-fable-5.1[1m]".into())
        );
    }

    #[test]
    fn raw_advertised_opus_id_preferred_over_alias() {
        let values = strings(&["default", "opus", "sonnet"]);
        assert_eq!(
            resolve_model(Some("opus"), &values).unwrap(),
            ModelDecision::Apply("opus".into())
        );
    }

    #[test]
    fn opus_alias_falls_back_to_default() {
        assert_eq!(
            resolve_model(Some("opus"), &claude_values()).unwrap(),
            ModelDecision::Apply("default".into())
        );
    }

    #[test]
    fn typo_errs_with_valid_list() {
        let err = resolve_model(Some("bogus"), &claude_values()).unwrap_err();
        assert_eq!(
            err,
            ModelResolutionError::NotAdvertised(ModelNotAdvertised {
                want: "bogus".into(),
                valid: claude_values()
            })
        );
    }

    #[test]
    fn unadvertised_fable_lists_valid_models() {
        assert_eq!(
            resolve_model(Some("fable"), &["sonnet".to_string()]).unwrap_err(),
            ModelResolutionError::NotAdvertised(ModelNotAdvertised {
                want: "fable".into(),
                valid: strings(&["sonnet"])
            })
        );
    }

    #[test]
    fn derives_versioned_claude_ids_from_acp_option_names() {
        assert_eq!(
            derive_versioned_claude_id("opus", "Opus 5.6").as_deref(),
            Some("claude-opus-5-6")
        );
        assert_eq!(
            derive_versioned_claude_id("sonnet", "Sonnet 5.6").as_deref(),
            Some("claude-sonnet-5-6")
        );
        assert_eq!(
            derive_versioned_claude_id("fable", "Fable 5.2").as_deref(),
            Some("claude-fable-5-2")
        );
        assert_eq!(
            derive_versioned_claude_id("haiku", "Haiku 5.5").as_deref(),
            Some("claude-haiku-5-5")
        );
        assert_eq!(
            derive_versioned_claude_id("sonnet[1m]", "Claude Sonnet 5.6 (1M context)").as_deref(),
            Some("claude-sonnet-5-6[1m]")
        );
        assert_eq!(
            derive_versioned_claude_id("default", "Default (recommended)"),
            None
        );
        assert_eq!(
            derive_versioned_claude_id("claude-opus-5-5", "Opus 5.5"),
            None
        );
        assert_eq!(derive_versioned_claude_id("opus", "opus"), None);
    }

    #[test]
    fn normalizes_claude_shorthand_model_spellings() {
        assert_eq!(
            normalize_claude_shorthand("opus-5.6").as_deref(),
            Some("claude-opus-5-6")
        );
        assert_eq!(
            normalize_claude_shorthand("sonnet-5.6").as_deref(),
            Some("claude-sonnet-5-6")
        );
        assert_eq!(
            normalize_claude_shorthand("fable-5.2").as_deref(),
            Some("claude-fable-5-2")
        );
        assert_eq!(
            normalize_claude_shorthand("opus-5.5").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            normalize_claude_shorthand("sonnet-5.5").as_deref(),
            Some("claude-sonnet-5-5")
        );
        assert_eq!(
            normalize_claude_shorthand("claude-opus-5.6").as_deref(),
            Some("claude-opus-5-6")
        );
        assert_eq!(normalize_claude_shorthand("claude-opus-5-6"), None);
        assert_eq!(normalize_claude_shorthand("gpt-5.6-sol"), None);
    }

    #[test]
    fn caps_and_resolve_expose_latest_claude_versions_alongside_5_5() {
        let named = |pairs: &[(&str, &str)]| -> Vec<SessionConfigSelectOption> {
            pairs
                .iter()
                .map(|(v, n)| SessionConfigSelectOption::new((*v).to_string(), (*n).to_string()))
                .collect()
        };
        let opts = vec![SessionConfigOption::select(
            "model",
            "Model",
            "default",
            named(&[
                ("default", "Default (recommended)"),
                ("opus", "Opus 5.6"),
                ("fable", "Fable 5.2"),
                ("sonnet", "Sonnet 5.6"),
                ("haiku", "Haiku 5.5"),
                ("claude-opus-5-5", "Opus 5.5"),
                ("claude-sonnet-5-5", "Sonnet 5.5"),
                ("claude-fable-5-1", "Fable 5.1"),
            ]),
        )
        .category(Cat::Model)];

        let caps = caps_from_config_options(&opts);
        assert_eq!(
            caps.models,
            strings(&[
                "default",
                "opus",
                "claude-opus-5-6",
                "fable",
                "claude-fable-5-2",
                "sonnet",
                "claude-sonnet-5-6",
                "haiku",
                "claude-haiku-5-5",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-fable-5-1",
            ])
        );

        let (_, _, select_opts) = model_options(&opts).unwrap();
        for (req, expected) in [
            ("claude-opus-5-6", "opus"),
            ("opus-5.6", "opus"),
            ("claude-sonnet-5-6", "sonnet"),
            ("sonnet-5.6", "sonnet"),
            ("claude-fable-5-2", "fable"),
            ("fable-5.2", "fable"),
            ("claude-haiku-5-5", "haiku"),
            ("haiku-5.5", "haiku"),
            ("claude-opus-5-5", "claude-opus-5-5"),
            ("opus-5.5", "claude-opus-5-5"),
            ("claude-sonnet-5-5", "claude-sonnet-5-5"),
            ("sonnet-5.5", "claude-sonnet-5-5"),
            ("opus", "opus"),
            ("sonnet", "sonnet"),
            ("fable", "fable"),
        ] {
            assert_eq!(
                resolve_model_options(Some(req), &select_opts).unwrap(),
                ModelDecision::Apply(expected.to_string()),
                "request {req} should resolve to {expected}"
            );
        }
    }

    #[test]
    fn codex_base_id_is_valid() {
        assert_eq!(
            resolve_model(Some("gpt-5.5"), &["gpt-5.5".to_string()]).unwrap(),
            ModelDecision::Apply("gpt-5.5".into())
        );
    }

    #[test]
    fn hyphenated_gpt_5_6_sol_alias_maps_to_canonical_id() {
        assert_eq!(
            resolve_model(Some("gpt-5-6-sol"), &["gpt-5.6-sol".to_string()]).unwrap(),
            ModelDecision::Apply("gpt-5.6-sol".into())
        );
    }

    #[test]
    fn raw_advertised_hyphenated_gpt_5_6_sol_wins_over_alias() {
        assert_eq!(
            resolve_model(
                Some("gpt-5-6-sol"),
                &["gpt-5-6-sol".to_string(), "gpt-5.6-sol".to_string()]
            )
            .unwrap(),
            ModelDecision::Apply("gpt-5-6-sol".into())
        );
    }

    #[test]
    fn model_id_effort_recognizes_reasoning_suffixes_only() {
        assert_eq!(model_id_base("gpt-5.6-sol[xhigh]"), "gpt-5.6-sol");
        assert_eq!(model_id_effort("gpt-5.6-sol[xhigh]"), Some("xhigh"));
        assert_eq!(model_id_base("gpt-5.5/xhigh"), "gpt-5.5");
        assert_eq!(model_id_effort("gpt-5.5/xhigh"), Some("xhigh"));
        assert_eq!(model_id_base("sonnet[1m]"), "sonnet[1m]");
        assert_eq!(model_id_effort("sonnet[1m]"), None);
    }

    #[test]
    fn model_state_resolves_model_and_bracket_effort_suffix() {
        let values = strings(&[
            "gpt-5.6-sol[medium]",
            "gpt-5.6-sol[high]",
            "gpt-5.6-sol[xhigh]",
        ]);
        assert_eq!(
            resolve_model_state(
                Some("gpt-5.6-sol"),
                Some(Effort::Xhigh),
                "gpt-5.6-sol[medium]",
                &values,
            )
            .unwrap(),
            ModelDecision::Apply("gpt-5.6-sol[xhigh]".into())
        );
    }

    #[test]
    fn model_state_resolves_model_and_slash_effort_suffix() {
        let values = strings(&["gpt-5.5/medium", "gpt-5.5/high", "gpt-5.5/xhigh"]);
        assert_eq!(
            resolve_model_state(
                Some("gpt-5.5"),
                Some(Effort::High),
                "gpt-5.5/medium",
                &values,
            )
            .unwrap(),
            ModelDecision::Apply("gpt-5.5/high".into())
        );
    }

    #[test]
    fn model_state_effort_only_uses_current_model_base() {
        let values = strings(&[
            "gpt-5.5/medium",
            "gpt-5.5/xhigh",
            "gpt-5.6-sol/medium",
            "gpt-5.6-sol/xhigh",
        ]);
        assert_eq!(
            resolve_model_state(None, Some(Effort::Xhigh), "gpt-5.6-sol/medium", &values).unwrap(),
            ModelDecision::Apply("gpt-5.6-sol/xhigh".into())
        );
    }

    #[test]
    fn model_state_plain_model_does_not_consume_separate_effort() {
        let values = strings(&["default", "haiku"]);
        assert_eq!(
            resolve_model_state(Some("haiku"), Some(Effort::High), "default", &values).unwrap(),
            ModelDecision::Apply("haiku".into())
        );
        assert_eq!(
            resolve_model_state(None, Some(Effort::High), "default", &values).unwrap(),
            ModelDecision::Default
        );
    }

    #[test]
    fn model_state_unadvertised_effort_errors_with_catalog() {
        let values = strings(&["gpt-5.6-sol[medium]", "gpt-5.6-sol[high]"]);
        let err = resolve_model_state(
            Some("gpt-5.6-sol"),
            Some(Effort::Xhigh),
            "gpt-5.6-sol[medium]",
            &values,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ModelResolutionError::NotAdvertised(ModelNotAdvertised {
                want: "gpt-5.6-sol with effort xhigh".into(),
                valid: values,
            })
        );
    }

    #[test]
    fn model_values_reads_ungrouped_model_option() {
        let opts = [select_opt(
            "model",
            Some(Cat::Model),
            "default",
            &["default", "haiku"],
        )];
        assert_eq!(
            model_values(&opts),
            Some((
                "model".into(),
                "default".into(),
                strings(&["default", "haiku"])
            ))
        );
    }

    #[test]
    fn model_values_flattens_grouped_model_option() {
        let groups = vec![
            SessionConfigSelectGroup::new(
                "claude",
                "Claude",
                options(&["default", "claude-fable-5[1m]", "haiku"]),
            ),
            SessionConfigSelectGroup::new("codex", "Codex", options(&["gpt-5.5"])),
        ];
        let opt =
            SessionConfigOption::select("model", "model", "default", groups).category(Cat::Model);
        assert_eq!(
            model_values(&[opt]),
            Some((
                "model".into(),
                "default".into(),
                strings(&["default", "claude-fable-5[1m]", "haiku", "gpt-5.5"])
            ))
        );
    }

    #[test]
    fn caps_from_config_options_exposes_fable_models() {
        let opts = vec![select_opt(
            "model",
            Some(Cat::Model),
            "sonnet",
            &[
                "default",
                "claude-fable-5[1m]",
                "claude-fable-5.1[1m]",
                "fable",
                "sonnet",
            ],
        )];
        let caps = caps_from_config_options(&opts);
        assert_eq!(caps.current_model.as_deref(), Some("sonnet"));
        assert_eq!(
            caps.models,
            vec![
                "default",
                "claude-fable-5[1m]",
                "claude-fable-5.1[1m]",
                "fable",
                "sonnet",
            ]
        );
        assert!(caps.model_configurable);
    }

    #[test]
    fn model_values_falls_back_to_id_for_other_category() {
        let opts = [select_opt(
            "model",
            Some(Cat::Other("_vendor".into())),
            "haiku",
            &["haiku"],
        )];
        assert_eq!(
            model_values(&opts),
            Some(("model".into(), "haiku".into(), strings(&["haiku"])))
        );
    }

    #[test]
    fn model_values_falls_back_to_id_for_missing_category() {
        let opts = [select_opt("model", None, "haiku", &["haiku"])];
        assert_eq!(
            model_values(&opts),
            Some(("model".into(), "haiku".into(), strings(&["haiku"])))
        );
    }

    #[test]
    fn non_matching_option_is_not_model_values() {
        let opts = [select_opt(
            "mode",
            Some(Cat::Mode),
            "read-only",
            &["read-only"],
        )];
        assert_eq!(model_values(&opts), None);
    }

    #[test]
    fn mode_values_reads_mode_select() {
        let opts = [select_opt(
            "mode",
            Some(Cat::Mode),
            "default",
            &["default", "plan"],
        )];
        assert_eq!(
            mode_values(&opts),
            Some((
                "mode".into(),
                "default".into(),
                strings(&["default", "plan"])
            ))
        );
    }

    #[test]
    fn effort_opt_reads_thought_level_and_filters_default() {
        let opts = [select_opt(
            "reasoning_effort",
            Some(Cat::ThoughtLevel),
            "high",
            &["default", "low", "medium", "high", "xhigh"],
        )];
        assert_eq!(
            effort_opt(&opts),
            Some(AdvertisedEffort {
                config_id: "reasoning_effort".into(),
                levels: strings(&["low", "medium", "high", "xhigh"])
            })
        );
    }

    #[test]
    fn caps_from_config_options_maps_all_three() {
        let opts = vec![
            select_opt(
                "model",
                Some(Cat::Model),
                "sonnet",
                &["default", "sonnet", "haiku"],
            ),
            select_opt(
                "reasoning_effort",
                Some(Cat::ThoughtLevel),
                "high",
                &["low", "medium", "high"],
            ),
            select_opt("mode", Some(Cat::Mode), "default", &["default", "plan"]),
        ];
        let caps = caps_from_config_options(&opts);
        assert_eq!(caps.current_model.as_deref(), Some("sonnet"));
        assert_eq!(caps.models, vec!["default", "sonnet", "haiku"]);
        assert_eq!(caps.effort_levels, vec!["low", "medium", "high"]);
        assert_eq!(caps.modes, vec!["default", "plan"]);
        assert_eq!(caps.current_mode.as_deref(), Some("default"));
    }

    #[test]
    fn none_effort_skips() {
        let adv = AdvertisedEffort {
            config_id: "effort".into(),
            levels: strings(&["low", "medium", "high"]),
        };
        assert_eq!(resolve_effort(None, &adv), EffortDecision::Skip);
    }

    #[test]
    fn high_effort_applies_when_advertised() {
        let adv = AdvertisedEffort {
            config_id: "effort".into(),
            levels: strings(&["low", "medium", "high"]),
        };
        assert_eq!(
            resolve_effort(Some(Effort::High), &adv),
            EffortDecision::Apply {
                config_id: "effort".into(),
                level: "high".into()
            }
        );
    }

    #[test]
    fn xhigh_falls_back_to_high_when_high_is_best_available() {
        let adv = AdvertisedEffort {
            config_id: "effort".into(),
            levels: strings(&["low", "medium", "high"]),
        };
        assert_eq!(
            resolve_effort(Some(Effort::Xhigh), &adv),
            EffortDecision::FellBack {
                config_id: "effort".into(),
                from: "xhigh".into(),
                to: "high".into()
            }
        );
    }

    #[test]
    fn max_effort_applies_when_advertised() {
        let adv = AdvertisedEffort {
            config_id: "effort".into(),
            levels: strings(&["low", "medium", "high", "max"]),
        };
        assert_eq!(
            resolve_effort(Some(Effort::Max), &adv),
            EffortDecision::Apply {
                config_id: "effort".into(),
                level: "max".into()
            }
        );
    }

    #[test]
    fn max_effort_falls_back_to_xhigh_for_codex_levels() {
        let adv = AdvertisedEffort {
            config_id: "reasoning_effort".into(),
            levels: strings(&["low", "medium", "high", "xhigh"]),
        };
        assert_eq!(
            resolve_effort(Some(Effort::Max), &adv),
            EffortDecision::FellBack {
                config_id: "reasoning_effort".into(),
                from: "max".into(),
                to: "xhigh".into()
            }
        );
    }

    #[test]
    fn effort_level_name_maps_max_to_max() {
        assert_eq!(effort_level_name(Effort::Max), "max");
    }

    #[test]
    fn unsupported_effort_error_matches_message_or_data() {
        assert!(is_unsupported_effort_error(
            -32603,
            "Invalid value for effort",
            None
        ));
        assert!(is_unsupported_effort_error(
            -32603,
            "internal error",
            Some(&json!("unsupported value: xhigh"))
        ));
        assert!(!is_unsupported_effort_error(-32603, "usage_update", None));
        assert!(!is_unsupported_effort_error(-32000, "Invalid value", None));
    }
}
