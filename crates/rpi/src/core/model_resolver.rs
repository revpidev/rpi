//! Model resolution, scoping, and initial selection.
//!
//! Port of `packages/coding-agent/src/core/model-resolver.ts` @ pi 0.84.1+
//! (4181f66), plus `defaults.ts` (`DEFAULT_THINKING_LEVEL`).
//!
//! Side effects are lifted to the caller: upstream prints warnings/errors and
//! `process.exit(1)` inside `findInitialModel`; here the fallible path returns
//! `Err(display_message)` and the app layer prints to stderr and exits 1.

use rpi_ai::models::models_are_equal;
use rpi_ai::types::{Model, ModelThinkingLevel as ThinkingLevel};

use crate::cli::args::parse_thinking_level;
use crate::core::model_runtime::ModelRuntime;

/// `DEFAULT_THINKING_LEVEL` (defaults.ts:3).
pub const DEFAULT_THINKING_LEVEL: ThinkingLevel = ThinkingLevel::Medium;

/// `defaultModelPerProvider` (model-resolver.ts:20-62 @ b4afdddf) — ids
/// pinned to the upstream commit; unknown providers fall through to
/// "first available". The 2026-11-28 catalog refresh retired three pinned
/// ids, so those rows follow the upstream v1.7.0 table instead:
/// mistral `devstral-medium-latest` → `mistral-medium-latest` and both
/// Cloudflare providers `kimi-k2.7-code` → `glm-5.3`. The 2026-12-08
/// refresh retired `kimi-k2.7-code` on opencode as well (the upstream table
/// still names it); opencode takes `kimi-k3.1-pro`, the Kimi line's
/// successor there and the id upstream pins for opencode-go.
pub const DEFAULT_MODEL_PER_PROVIDER: [(&str, &str); 43] = [
    ("amazon-bedrock", "us.anthropic.claude-opus-5-5"),
    ("ant-ling", "Ling-3.1-flash"),
    ("anthropic", "claude-opus-5-5"),
    ("openai", "gpt-6.2-sol"),
    ("azure", "gpt-6.2-sol"),
    ("openai-codex", "gpt-6.2-sol"),
    // `deepseek-v4.1-flash` since the Pi v1.10.0 catalog refresh retired
    // `balanced` (upstream v1.10.0 default model); post-login selection falls
    // back to catalog order when the account catalog lacks it
    // (complete_provider_authentication).
    ("radius", "deepseek-v4.1-flash"),
    ("nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b"),
    ("deepseek", "deepseek-v4-pro"),
    ("google", "gemini-4-argon"),
    ("google-vertex", "gemini-4-argon"),
    ("google-ai-ultra", "gemini-4-hydrogen"),
    ("github-copilot", "gpt-6.1-sol"),
    ("openrouter", "moonshotai/kimi-k2.7-code"),
    ("vercel-ai-gateway", "zai/glm-5.3"),
    ("xai", "grok-4.7"),
    ("groq", "openai/gpt-oss-120b"),
    ("cerebras", "gpt-oss-120b"),
    ("zai", "glm-5.3"),
    ("zai-coding-cn", "glm-5.3"),
    ("mistral", "mistral-medium-latest"),
    ("minimax", "MiniMax-M3"),
    ("minimax-cn", "MiniMax-M3"),
    ("moonshotai", "kimi-k2.7-code"),
    ("moonshotai-cn", "kimi-k2.7-code"),
    ("huggingface", "moonshotai/Kimi-K2.7-Code"),
    ("fireworks", "accounts/fireworks/models/kimi-k3"),
    ("together", "moonshotai/Kimi-K3"),
    ("baseten", "zai-org/GLM-5.3"),
    ("opencode", "kimi-k3.1-pro"),
    ("opencode-go", "kimi-k3.1-pro"),
    ("kimi-coding", "kimi-for-coding"),
    ("meta", "muse-spark-1.3"),
    ("cloudflare-workers-ai", "@cf/zai-org/glm-5.3"),
    ("cloudflare-ai-gateway", "workers-ai/@cf/zai-org/glm-5.3"),
    ("qwen-token-plan", "qwen3.8-max"),
    ("qwen-token-plan-cn", "qwen3.8-max"),
    ("qwen-token-plan-individual", "qwen3.8-max"),
    ("qwen-token-plan-individual-cn", "qwen3.8-max"),
    ("xiaomi", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-cn", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-ams", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-sgp", "mimo-v2.6-pro"),
];

/// `defaultModelPerProvider` lookup (`hasDefaultModelProvider` /
/// `defaultModelPerProvider[providerId]`, interactive-mode.ts:246-248,
/// 5103) — used by the post-login model auto-selection.
pub(crate) fn default_model_for_provider(provider: &str) -> Option<&'static str> {
    DEFAULT_MODEL_PER_PROVIDER
        .iter()
        .find(|(p, _)| *p == provider)
        .map(|(_, id)| *id)
}
/// `ScopedModel` (model-resolver.ts:55-59).
#[derive(Debug, Clone)]
pub struct ScopedModel {
    pub model: Model,
    /// Thinking level if explicitly specified in pattern (e.g., "model:high").
    pub thinking_level: Option<ThinkingLevel>,
}

/// `isAlias` (model-resolver.ts:65-72): ends with `-latest`, or does not end
/// with a `-YYYYMMDD` date suffix.
fn is_alias(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    let bytes = id.as_bytes();
    if bytes.len() < 9 {
        return true;
    }
    let tail = &bytes[bytes.len() - 9..];
    !(tail[0] == b'-' && tail[1..].iter().all(|b| b.is_ascii_digit()))
}

fn split_provider_prefix(text: &str, models: &[Model]) -> Option<(String, String)> {
    let lower = text.to_lowercase();
    let mut best: Option<(String, String)> = None;
    for model in models {
        let prefix = model.provider.trim().to_lowercase();
        if prefix.is_empty()
            || best
                .as_ref()
                .is_some_and(|(provider, _)| provider.len() >= model.provider.len())
        {
            continue;
        }
        let Some(slash_index) = lower
            .get(prefix.len()..)
            .and_then(|suffix| suffix.find('/').map(|index| index + prefix.len()))
        else {
            continue;
        };
        if lower.get(..slash_index).map(str::trim) != Some(prefix.as_str()) {
            continue;
        }
        let model_text = text
            .get(slash_index + 1..)
            .map(str::trim)
            .unwrap_or_default();
        if !model_text.is_empty() {
            best = Some((model.provider.clone(), model_text.to_owned()));
        }
    }
    best
}

/// `findExactModelReferenceMatch` (model-resolver.ts:79-121).
pub fn find_exact_model_reference_match(
    model_reference: &str,
    available_models: &[Model],
) -> Option<Model> {
    let trimmed = model_reference.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.to_lowercase();

    let canonical_matches: Vec<&Model> = available_models
        .iter()
        .filter(|model| format!("{}/{}", model.provider, model.id).to_lowercase() == normalized)
        .collect();
    if canonical_matches.len() == 1 {
        return Some(canonical_matches[0].clone());
    }
    if canonical_matches.len() > 1 {
        return None;
    }

    if let Some((provider, model_id)) = split_provider_prefix(trimmed, available_models) {
        let provider_matches: Vec<&Model> = available_models
            .iter()
            .filter(|model| {
                model.provider.eq_ignore_ascii_case(&provider)
                    && model.id.eq_ignore_ascii_case(&model_id)
            })
            .collect();
        if provider_matches.len() == 1 {
            return Some(provider_matches[0].clone());
        }
        if provider_matches.len() > 1 {
            return None;
        }
    }

    let id_matches: Vec<&Model> = available_models
        .iter()
        .filter(|model| model.id.to_lowercase() == normalized)
        .collect();
    if id_matches.len() == 1 {
        Some(id_matches[0].clone())
    } else {
        None
    }
}

/// `tryMatchModel` (model-resolver.ts:127-157).
fn try_match_model(model_pattern: &str, available_models: &[Model]) -> Option<Model> {
    if let Some(exact) = find_exact_model_reference_match(model_pattern, available_models) {
        return Some(exact);
    }

    let lower = model_pattern.to_lowercase();
    let matches: Vec<&Model> = available_models
        .iter()
        .filter(|m| m.id.to_lowercase().contains(&lower) || m.name.to_lowercase().contains(&lower))
        .collect();
    if matches.is_empty() {
        return None;
    }

    // A provider's rank goes first: "qwen3.8" must not pick llama.cpp's
    // draft model over the preset using it (model-resolver.ts:292-299 @
    // 23b38e60).
    let lowest_rank = matches
        .iter()
        .map(|m| m.rank.unwrap_or(0))
        .min()
        .unwrap_or(0);
    let ranked: Vec<&Model> = matches
        .into_iter()
        .filter(|m| m.rank.unwrap_or(0) == lowest_rank)
        .collect();
    let mut aliases: Vec<&Model> = ranked.iter().copied().filter(|m| is_alias(&m.id)).collect();
    let mut pool = if aliases.is_empty() {
        ranked
    } else {
        aliases.sort_by(|a, b| b.id.cmp(&a.id));
        aliases
    };
    pool.sort_by(|a, b| b.id.cmp(&a.id));
    pool.first().map(|model| (*model).clone())
}

/// `ParsedModelResult` (model-resolver.ts:159-164).
#[derive(Debug, Default)]
pub struct ParsedModelResult {
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub warning: Option<String>,
}

fn build_fallback_model(
    provider: &str,
    model_id: &str,
    available_models: &[Model],
) -> Option<Model> {
    let provider_models: Vec<&Model> = available_models
        .iter()
        .filter(|m| m.provider == provider)
        .collect();
    if provider_models.is_empty() {
        return None;
    }
    let base_model = match default_model_for_provider(provider) {
        Some(default_id) => provider_models
            .iter()
            .find(|m| m.id == default_id)
            .copied()
            .unwrap_or(provider_models[0]),
        None => provider_models[0],
    };
    let mut model = base_model.clone();
    model.id = model_id.to_owned();
    model.name = model_id.to_owned();
    Some(model)
}

/// `parseModelPattern` (model-resolver.ts:195-248).
pub fn parse_model_pattern(
    pattern: &str,
    available_models: &[Model],
    allow_invalid_thinking_level_fallback: bool,
) -> ParsedModelResult {
    // Try exact match first.
    if let Some(exact) = try_match_model(pattern, available_models) {
        return ParsedModelResult {
            model: Some(exact),
            thinking_level: None,
            warning: None,
        };
    }

    let Some(last_colon_index) = pattern.rfind(':') else {
        return ParsedModelResult::default();
    };
    let prefix = &pattern[..last_colon_index];
    let suffix = &pattern[last_colon_index + 1..];

    if let Some(level) = parse_thinking_level(suffix) {
        // Valid thinking level — recurse on prefix and use this level.
        let result = parse_model_pattern(
            prefix,
            available_models,
            allow_invalid_thinking_level_fallback,
        );
        if result.model.is_some() {
            return ParsedModelResult {
                model: result.model,
                thinking_level: if result.warning.is_some() {
                    None
                } else {
                    Some(level)
                },
                warning: result.warning,
            };
        }
        result
    } else {
        if !allow_invalid_thinking_level_fallback {
            // Strict mode (CLI --model parsing): treat the suffix as part of
            // the model id and fail.
            return ParsedModelResult::default();
        }
        // Scope mode: recurse on prefix and warn.
        let result = parse_model_pattern(
            prefix,
            available_models,
            allow_invalid_thinking_level_fallback,
        );
        if result.model.is_some() {
            return ParsedModelResult {
                model: result.model,
                thinking_level: None,
                warning: Some(format!(
                    "Invalid thinking level \"{suffix}\" in pattern \"{pattern}\". Using default instead."
                )),
            };
        }
        result
    }
}

// ============================================================================
// minimatch subset (model-resolver.ts:307-310)
// ============================================================================

/// `minimatch(value, pattern, { nocase: true })` subset: `*` (within a path
/// segment), `**` (across segments), `?`, and `[...]` character classes with
/// ranges and `!`/`^` negation. Brace expansion and extglobs are not needed
/// by the model-scope patterns and are not supported.
pub fn minimatch_nocase(value: &str, pattern: &str) -> bool {
    let value: Vec<char> = value.to_lowercase().chars().collect();
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    glob_match(&value, &normalize_globstars(&pattern))
}

/// node minimatch treats `**` as a globstar only when it forms a complete
/// path segment (bounded by `/` or the pattern edges); anywhere else it
/// collapses to a single `*`.
fn normalize_globstars(pattern: &[char]) -> Vec<char> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut i = 0;
    while i < pattern.len() {
        if pattern[i] == '*' && i + 1 < pattern.len() && pattern[i + 1] == '*' {
            let segment_start = i == 0 || pattern[i - 1] == '/';
            let segment_end = i + 2 == pattern.len() || pattern[i + 2] == '/';
            if segment_start && segment_end {
                out.push('*');
                out.push('*');
            } else {
                out.push('*');
            }
            i += 2;
            continue;
        }
        out.push(pattern[i]);
        i += 1;
    }
    out
}

fn glob_match(value: &[char], pattern: &[char]) -> bool {
    fn inner(
        value: &[char],
        pattern: &[char],
        memo: &mut std::collections::HashMap<(usize, usize), bool>,
    ) -> bool {
        let key = (value.len(), pattern.len());
        if let Some(result) = memo.get(&key) {
            return *result;
        }
        let result = if pattern.is_empty() {
            value.is_empty()
        } else if pattern[0] == '*' {
            let crosses_slash = pattern.len() > 1 && pattern[1] == '*';
            let zero_segments = crosses_slash
                && pattern.len() > 2
                && pattern[2] == '/'
                && inner(value, &pattern[3..], memo);
            let rest = if crosses_slash {
                &pattern[2..]
            } else {
                &pattern[1..]
            };
            zero_segments || {
                let mut matched = false;
                for count in 0..=value.len() {
                    if inner(&value[count..], rest, memo) {
                        matched = true;
                        break;
                    }
                    if !crosses_slash && count < value.len() && value[count] == '/' {
                        break;
                    }
                }
                matched
            }
        } else if value.is_empty() {
            false
        } else {
            match pattern[0] {
                '?' => value[0] != '/' && inner(&value[1..], &pattern[1..], memo),
                '[' => match match_class(pattern) {
                    Some(((ranges, negate), rest)) => {
                        let c = value[0];
                        let inside = ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
                        c != '/' && (inside != negate) && inner(&value[1..], rest, memo)
                    }
                    None => value[0] == '[' && inner(&value[1..], &pattern[1..], memo),
                },
                literal => value[0] == literal && inner(&value[1..], &pattern[1..], memo),
            }
        };
        memo.insert(key, result);
        result
    }

    // The suffix lengths identify the same (value_index, pattern_index)
    // subproblem. Memoizing them removes exponential repeated star branches.
    inner(value, pattern, &mut std::collections::HashMap::new())
}

/// A parsed `[...]` class: ranges plus negation flag.
type CharClass = (Vec<(char, char)>, bool);

/// Parse a `[...]` class at the head of `pattern`. Returns the ranges plus
/// negation flag and the pattern remainder, or `None` when the class is
/// unterminated (treated as a literal `[`, like minimatch).
fn match_class(pattern: &[char]) -> Option<(CharClass, &[char])> {
    debug_assert_eq!(pattern[0], '[');
    let mut i = 1;
    let negate = i < pattern.len() && (pattern[i] == '!' || pattern[i] == '^');
    if negate {
        i += 1;
    }
    let mut ranges: Vec<(char, char)> = Vec::new();
    let mut first = true;
    while i < pattern.len() && (pattern[i] != ']' || first) {
        first = false;
        let lo = pattern[i];
        if i + 2 < pattern.len() && pattern[i + 1] == '-' && pattern[i + 2] != ']' {
            ranges.push((lo, pattern[i + 2]));
            i += 3;
        } else {
            ranges.push((lo, lo));
            i += 1;
        }
    }
    if i >= pattern.len() {
        return None; // unterminated
    }
    let rest = &pattern[i + 1..];
    Some(((ranges, negate), rest))
}

// ============================================================================
// Model scope (--models)
// ============================================================================

/// All exact candidates for a model reference, without letting catalog order
/// discard duplicate ids across providers (d7f7e0dfe).
fn exact_reference_candidates(reference: &str, models: &[Model]) -> Vec<Model> {
    let normalized = reference.trim().to_lowercase();
    if normalized.is_empty() {
        return Vec::new();
    }
    let canonical: Vec<Model> = models
        .iter()
        .filter(|model| format!("{}/{}", model.provider, model.id).to_lowercase() == normalized)
        .cloned()
        .collect();
    if !canonical.is_empty() {
        return canonical;
    }
    if let Some((provider, model_id)) = split_provider_prefix(reference, models) {
        let named: Vec<Model> = models
            .iter()
            .filter(|model| {
                model.provider.eq_ignore_ascii_case(&provider)
                    && model.id.eq_ignore_ascii_case(&model_id)
            })
            .cloned()
            .collect();
        if !named.is_empty() {
            return named;
        }
    }
    models
        .iter()
        .filter(|model| model.id.to_lowercase() == normalized)
        .cloned()
        .collect()
}

fn scope_exact_reference(pattern: &str, models: &[Model]) -> (Vec<Model>, Option<ThinkingLevel>) {
    let candidates = exact_reference_candidates(pattern, models);
    if !candidates.is_empty() {
        return (candidates, None);
    }
    let Some(colon) = pattern.rfind(':') else {
        return (Vec::new(), None);
    };
    let Some(level) = parse_thinking_level(&pattern[colon + 1..]) else {
        return (Vec::new(), None);
    };
    (
        exact_reference_candidates(&pattern[..colon], models),
        Some(level),
    )
}

/// `ModelScopeDiagnostic` (model-resolver.ts:318-323).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelScopeDiagnostic {
    /// `"no-match" | "invalid-thinking-level" | "ambiguous"`.
    pub code: &'static str,
    pub message: String,
    pub pattern: String,
}

/// `ResolveModelScopeResult` (model-resolver.ts:268-271).
#[derive(Debug, Default)]
pub struct ResolveModelScopeResult {
    pub scoped_models: Vec<ScopedModel>,
    pub diagnostics: Vec<ModelScopeDiagnostic>,
}

/// `resolveModelScopeWithDiagnostics` (model-resolver.ts:273-353).
pub async fn resolve_model_scope_with_diagnostics(
    patterns: &[String],
    model_runtime: &ModelRuntime,
) -> ResolveModelScopeResult {
    let available_models = model_runtime.get_available(None).await.unwrap_or_default();
    let mut scoped_models: Vec<ScopedModel> = Vec::new();
    let mut diagnostics: Vec<ModelScopeDiagnostic> = Vec::new();

    for pattern in patterns {
        // Check if pattern contains glob characters.
        if pattern.contains('*') || pattern.contains('?') || pattern.contains('[') {
            // Extract optional thinking level suffix (e.g., "provider/*:high").
            let mut glob_pattern = pattern.as_str();
            let mut thinking_level: Option<ThinkingLevel> = None;
            if let Some(colon_idx) = pattern.rfind(':') {
                let suffix = &pattern[colon_idx + 1..];
                if let Some(level) = parse_thinking_level(suffix) {
                    thinking_level = Some(level);
                    glob_pattern = &pattern[..colon_idx];
                }
            }

            if let Some(exact) = find_exact_model_reference_match(glob_pattern, &available_models) {
                if !scoped_models
                    .iter()
                    .any(|sm| models_are_equal(Some(&sm.model), Some(&exact)))
                {
                    scoped_models.push(ScopedModel {
                        model: exact,
                        thinking_level,
                    });
                }
                continue;
            }

            // Match against "provider/modelId" format OR just model ID.
            let matching: Vec<Model> = available_models
                .iter()
                .filter(|m| {
                    let full_id = format!("{}/{}", m.provider, m.id);
                    minimatch_nocase(&full_id, glob_pattern)
                        || minimatch_nocase(&m.id, glob_pattern)
                })
                .cloned()
                .collect();

            if matching.is_empty() {
                diagnostics.push(ModelScopeDiagnostic {
                    code: "no-match",
                    message: format!("No models match pattern \"{pattern}\""),
                    pattern: pattern.clone(),
                });
                continue;
            }
            for model in matching {
                if !scoped_models
                    .iter()
                    .any(|sm| models_are_equal(Some(&sm.model), Some(&model)))
                {
                    scoped_models.push(ScopedModel {
                        model,
                        thinking_level,
                    });
                }
            }
            continue;
        }

        let (exact_candidates, exact_thinking) = scope_exact_reference(pattern, &available_models);
        let providers: std::collections::BTreeSet<&str> = exact_candidates
            .iter()
            .map(|model| model.provider.as_str())
            .collect();
        if providers.len() > 1 {
            diagnostics.push(ModelScopeDiagnostic {
                code: "ambiguous",
                message: format!(
                    "Pattern \"{pattern}\" matches several providers: {}. Use provider/id to choose one.",
                    providers.into_iter().collect::<Vec<_>>().join(", ")
                ),
                pattern: pattern.clone(),
            });
            for model in exact_candidates {
                if !scoped_models
                    .iter()
                    .any(|sm| models_are_equal(Some(&sm.model), Some(&model)))
                {
                    scoped_models.push(ScopedModel {
                        model,
                        thinking_level: exact_thinking,
                    });
                }
            }
            continue;
        }

        let ParsedModelResult {
            model,
            thinking_level,
            warning,
        } = parse_model_pattern(pattern, &available_models, true);

        if let Some(warning) = warning {
            diagnostics.push(ModelScopeDiagnostic {
                code: "invalid-thinking-level",
                message: warning,
                pattern: pattern.clone(),
            });
        }

        let Some(model) = model else {
            diagnostics.push(ModelScopeDiagnostic {
                code: "no-match",
                message: format!("No models match pattern \"{pattern}\""),
                pattern: pattern.clone(),
            });
            continue;
        };

        if !scoped_models
            .iter()
            .any(|sm| models_are_equal(Some(&sm.model), Some(&model)))
        {
            scoped_models.push(ScopedModel {
                model,
                thinking_level,
            });
        }
    }

    ResolveModelScopeResult {
        scoped_models,
        diagnostics,
    }
}

// ============================================================================
// CLI model resolution
// ============================================================================

/// `ResolveCliModelResult` (model-resolver.ts:363-372).
#[derive(Debug, Default)]
pub struct ResolveCliModelResult {
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub warning: Option<String>,
    /// Error message suitable for CLI display. When set, model is `None`.
    pub error: Option<String>,
}

pub struct ResolveCliModelOptions<'a> {
    pub cli_provider: Option<&'a str>,
    pub cli_model: Option<&'a str>,
    pub cli_thinking: Option<ThinkingLevel>,
    pub model_runtime: &'a ModelRuntime,
}

/// `resolveCliModel` (model-resolver.ts:385-556).
pub fn resolve_cli_model(options: ResolveCliModelOptions) -> ResolveCliModelResult {
    let ResolveCliModelOptions {
        cli_provider,
        cli_model,
        cli_thinking,
        model_runtime,
    } = options;

    let Some(cli_model) = cli_model else {
        return ResolveCliModelResult::default();
    };

    // Important: use *all* models here, not just models with pre-configured
    // auth. This allows "--api-key" to be used for first-time setup.
    let available_models = model_runtime.get_models(None);
    if available_models.is_empty() {
        return ResolveCliModelResult {
            error: Some(
                "No models available. Check your installation or add models to models.json."
                    .to_owned(),
            ),
            ..Default::default()
        };
    }

    // Build canonical provider lookup (case-insensitive).
    let mut provider_map: Vec<(String, String)> = Vec::new();
    for m in &available_models {
        let lower = m.provider.to_lowercase();
        if !provider_map.iter().any(|(l, _)| *l == lower) {
            provider_map.push((lower, m.provider.clone()));
        }
    }
    let lookup = |name: &str| -> Option<String> {
        let lower = name.to_lowercase();
        provider_map
            .iter()
            .find(|(l, _)| *l == lower)
            .map(|(_, canonical)| canonical.clone())
    };

    let mut provider = cli_provider.and_then(lookup);
    if cli_provider.is_some() && provider.is_none() {
        return ResolveCliModelResult {
            error: Some(format!(
                "Unknown provider \"{}\". Use --list-models to see available providers/models.",
                cli_provider.unwrap_or_default()
            )),
            ..Default::default()
        };
    }

    // If no explicit --provider, try to interpret "provider/model" format
    // first (model-resolver.ts:423-442).
    let mut pattern = cli_model.to_owned();
    let mut inferred_provider = false;

    if provider.is_none()
        && let Some((canonical, model_text)) = split_provider_prefix(cli_model, &available_models)
    {
        provider = Some(canonical);
        pattern = model_text;
        inferred_provider = true;
    }

    // No provider inferred: try exact matches without provider inference
    // (handles ids that naturally contain slashes). Bare exact IDs can exist
    // in multiple providers, so do not choose by catalog order — prefer the
    // sole authenticated provider; otherwise require an explicit provider to
    // avoid silently selecting an unusable provider
    // (model-resolver.ts:464-502, commits b04faa2da et al.).
    if provider.is_none() {
        let lower = cli_model.to_lowercase();
        let exact_matches: Vec<&Model> = available_models
            .iter()
            .filter(|m| {
                m.id.to_lowercase() == lower
                    || format!("{}/{}", m.provider, m.id).to_lowercase() == lower
            })
            .collect();
        if exact_matches.len() == 1 {
            return ResolveCliModelResult {
                model: Some(exact_matches[0].clone()),
                ..Default::default()
            };
        }
        if exact_matches.len() > 1 {
            let authenticated: Vec<&&Model> = exact_matches
                .iter()
                .filter(|m| model_runtime.has_configured_auth(&m.provider))
                .collect();
            if authenticated.len() == 1 {
                return ResolveCliModelResult {
                    model: Some((*authenticated[0]).clone()),
                    ..Default::default()
                };
            }
            let mut matches_display: Vec<String> = exact_matches
                .iter()
                .map(|m| format!("{}/{}", m.provider, m.id))
                .collect();
            matches_display.sort();
            let matches_str = matches_display.join(", ");
            let auth_hint = if authenticated.is_empty() {
                "No matching provider is authenticated."
            } else {
                "More than one matching provider is authenticated."
            };
            return ResolveCliModelResult {
                model: None,
                error: Some(format!(
                    "Model \"{cli_model}\" is ambiguous across providers: {matches_str}. {auth_hint} Use --provider or provider/model."
                )),
                ..Default::default()
            };
        }
    }

    if cli_provider.is_some() && provider.is_some() {
        // Tolerate --model <provider>/<pattern> by stripping the prefix.
        let provider_name = provider.clone().unwrap_or_default();
        let prefix = format!("{provider_name}/");
        if cli_model.to_lowercase().starts_with(&prefix.to_lowercase()) {
            pattern = cli_model[prefix.len()..].to_owned();
        }
    }

    let candidates: Vec<Model> = match &provider {
        Some(provider) => available_models
            .iter()
            .filter(|m| m.provider == *provider)
            .cloned()
            .collect(),
        None => available_models.clone(),
    };
    let ParsedModelResult {
        model,
        thinking_level,
        warning,
    } = parse_model_pattern(&pattern, &candidates, false);

    if let Some(model) = model {
        // Prefer an authenticated exact raw-id match over an unauthenticated
        // provider-inferred match (model-resolver.ts:469-491).
        if inferred_provider {
            let raw_exact_matches: Vec<&Model> = available_models
                .iter()
                .filter(|m| {
                    m.id.to_lowercase() == cli_model.to_lowercase()
                        && !models_are_equal(Some(m), Some(&model))
                })
                .collect();
            if !raw_exact_matches.is_empty() && !model_runtime.has_configured_auth(&model.provider)
            {
                let authenticated: Vec<&&Model> = raw_exact_matches
                    .iter()
                    .filter(|m| model_runtime.has_configured_auth(&m.provider))
                    .collect();
                if authenticated.len() == 1 {
                    return ResolveCliModelResult {
                        model: Some((*authenticated[0]).clone()),
                        ..Default::default()
                    };
                }
            }
        }
        return ResolveCliModelResult {
            model: Some(model),
            thinking_level,
            warning,
            error: None,
        };
    }

    // Provider inferred but no match within it: fall back to the full input
    // as a raw model id across all models (OpenRouter-style ids).
    if inferred_provider {
        let lower = cli_model.to_lowercase();
        if let Some(exact) = available_models.iter().find(|m| {
            m.id.to_lowercase() == lower
                || format!("{}/{}", m.provider, m.id).to_lowercase() == lower
        }) {
            return ResolveCliModelResult {
                model: Some(exact.clone()),
                ..Default::default()
            };
        }
        let fallback = parse_model_pattern(cli_model, &available_models, false);
        if fallback.model.is_some() {
            return ResolveCliModelResult {
                model: fallback.model,
                thinking_level: fallback.thinking_level,
                warning: fallback.warning,
                error: None,
            };
        }
    }

    if let Some(provider) = &provider {
        // Parse the thinking level suffix before building the fallback model,
        // but only when --thinking is not explicitly provided.
        let mut fallback_pattern = pattern.as_str();
        let mut fallback_thinking: Option<ThinkingLevel> = None;
        if cli_thinking.is_none()
            && let Some(last_colon) = pattern.rfind(':')
        {
            let suffix = &pattern[last_colon + 1..];
            if let Some(level) = parse_thinking_level(suffix) {
                fallback_pattern = &pattern[..last_colon];
                fallback_thinking = Some(level);
            }
        }

        if let Some(fallback_model) =
            build_fallback_model(provider, fallback_pattern, &available_models)
        {
            let requested_thinking = cli_thinking.or(fallback_thinking);
            let mut model = fallback_model;
            if requested_thinking.is_some() && requested_thinking != Some(ThinkingLevel::Off) {
                model.reasoning = true;
            }
            let fallback_warning = match warning {
                Some(warning) => format!(
                    "{warning} Model \"{fallback_pattern}\" not found for provider \"{provider}\". Using custom model id."
                ),
                None => format!(
                    "Model \"{fallback_pattern}\" not found for provider \"{provider}\". Using custom model id."
                ),
            };
            return ResolveCliModelResult {
                model: Some(model),
                thinking_level: fallback_thinking,
                warning: Some(fallback_warning),
                error: None,
            };
        }
    }

    let display = match &provider {
        Some(provider) => format!("{provider}/{pattern}"),
        None => cli_model.to_owned(),
    };
    ResolveCliModelResult {
        model: None,
        thinking_level: None,
        warning,
        error: Some(format!(
            "Model \"{display}\" not found. Use --list-models to see available models."
        )),
    }
}

// ============================================================================
// Initial model selection
// ============================================================================

/// `InitialModelResult` (model-resolver.ts:531-535).
#[derive(Debug)]
pub struct InitialModelResult {
    pub model: Option<Model>,
    pub thinking_level: ThinkingLevel,
    pub fallback_message: Option<String>,
}

/// Session-restore state for the initial thinking decision (sdk.ts:253-278).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumedThinking {
    /// No session data to restore (`hasExistingSession` false): a fresh
    /// session, including `/new`.
    NotResumed,
    /// The resumed branch carries a `thinking_level_change` entry.
    Present(ThinkingLevel),
    /// The resumed branch has no thinking entry. Upstream goes straight to
    /// the global default here and does **not** consult the per-model
    /// override; that branch is deliberately not a plain fallback.
    Missing,
}

/// Inputs of the shared initial thinking decision (02-design §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ThinkingInputs {
    /// `options.thinkingLevel` / `--thinking` (or `--model <pattern>:<level>`).
    pub cli: Option<ThinkingLevel>,
    pub resumed: ResumedThinking,
    /// `modelThinkingLevels["provider/id"]` for the resolved model.
    pub per_model: Option<ThinkingLevel>,
    pub global: Option<ThinkingLevel>,
}

/// Unclamped initial thinking level:
/// CLI > resumed entry present > per-model > global > `medium`.
/// A resumed session without a thinking entry goes straight to global.
pub(crate) fn resolve_initial_thinking(inputs: ThinkingInputs) -> ThinkingLevel {
    if let Some(level) = inputs.cli {
        return level;
    }
    match inputs.resumed {
        ResumedThinking::Present(level) => level,
        ResumedThinking::Missing => inputs.global.unwrap_or(DEFAULT_THINKING_LEVEL),
        ResumedThinking::NotResumed => inputs
            .per_model
            .or(inputs.global)
            .unwrap_or(DEFAULT_THINKING_LEVEL),
    }
}

pub struct FindInitialModelOptions<'a> {
    pub cli_provider: Option<&'a str>,
    pub cli_model: Option<&'a str>,
    pub scoped_models: &'a [ScopedModel],
    pub is_continuing: bool,
    pub default_provider: Option<&'a str>,
    pub default_model_id: Option<&'a str>,
    pub default_thinking_level: Option<ThinkingLevel>,
    /// `modelThinkingLevels` (settings-manager.ts `getAllModelThinkingLevels`),
    /// keyed `"provider/modelId"` (model-resolver.ts:549/568/581).
    pub model_thinking_levels: Option<&'a std::collections::BTreeMap<String, ThinkingLevel>>,
    pub model_runtime: &'a ModelRuntime,
}

/// `findInitialModel` (model-resolver.ts:543-610). The CLI-resolution error
/// path (`process.exit(1)` upstream `main.ts`) returns `Err(display_message)`.
/// The port folds `main.ts:buildSessionOptions`' CLI model selection in as
/// step 1; the scoped/saved-default steps keep upstream's thinking priority.
pub async fn find_initial_model(
    options: FindInitialModelOptions<'_>,
) -> Result<InitialModelResult, String> {
    let FindInitialModelOptions {
        cli_provider,
        cli_model,
        scoped_models,
        is_continuing,
        default_provider,
        default_model_id,
        default_thinking_level,
        model_thinking_levels,
        model_runtime,
    } = options;

    // 1. CLI args take priority.
    if cli_provider.is_some() && cli_model.is_some() {
        let resolved = resolve_cli_model(ResolveCliModelOptions {
            cli_provider,
            cli_model,
            cli_thinking: None,
            model_runtime,
        });
        if let Some(error) = resolved.error {
            return Err(error);
        }
        if let Some(model) = resolved.model {
            return Ok(InitialModelResult {
                model: Some(model),
                thinking_level: DEFAULT_THINKING_LEVEL,
                fallback_message: None,
            });
        }
    }

    // 2. Use first model from scoped models (skip if continuing/resuming).
    // Upstream prefers the pattern's own thinking suffix, then the per-model
    // override, then the global default (model-resolver.ts:566-574).
    if !scoped_models.is_empty() && !is_continuing {
        let first = &scoped_models[0];
        let per_model = model_thinking_levels.and_then(|levels| {
            levels
                .get(&format!("{}/{}", first.model.provider, first.model.id))
                .copied()
        });
        return Ok(InitialModelResult {
            model: Some(first.model.clone()),
            thinking_level: first.thinking_level.unwrap_or_else(|| {
                resolve_initial_thinking(ThinkingInputs {
                    cli: None,
                    resumed: ResumedThinking::NotResumed,
                    per_model,
                    global: default_thinking_level,
                })
            }),
            fallback_message: None,
        });
    }

    // 3. Try saved default from settings if auth is configured.
    // The per-model override is keyed by the saved default and wins over the
    // global default (model-resolver.ts:576-589).
    if let (Some(default_provider), Some(default_model_id)) = (default_provider, default_model_id)
        && let Some(found) = model_runtime.get_model(default_provider, default_model_id)
        && model_runtime.has_configured_auth(&found.provider)
    {
        let per_model = model_thinking_levels.and_then(|levels| {
            levels
                .get(&format!("{default_provider}/{default_model_id}"))
                .copied()
        });
        return Ok(InitialModelResult {
            model: Some(found),
            thinking_level: resolve_initial_thinking(ThinkingInputs {
                cli: None,
                resumed: ResumedThinking::NotResumed,
                per_model,
                global: default_thinking_level,
            }),
            fallback_message: None,
        });
    }

    // 4. Try first available model with valid API key.
    let available_models = model_runtime.get_available(None).await.unwrap_or_default();
    if !available_models.is_empty() {
        for (provider, default_id) in DEFAULT_MODEL_PER_PROVIDER {
            if let Some(found) = available_models
                .iter()
                .find(|m| m.provider == provider && m.id == default_id)
            {
                return Ok(InitialModelResult {
                    model: Some(found.clone()),
                    thinking_level: DEFAULT_THINKING_LEVEL,
                    fallback_message: None,
                });
            }
        }
        return Ok(InitialModelResult {
            model: Some(available_models[0].clone()),
            thinking_level: DEFAULT_THINKING_LEVEL,
            fallback_message: None,
        });
    }

    // 5. No model found.
    Ok(InitialModelResult {
        model: None,
        thinking_level: DEFAULT_THINKING_LEVEL,
        fallback_message: None,
    })
}

/// `restoreModelFromSession` result; print-side messages are surfaced as
/// data so the caller decides where they go (upstream writes to stdout/stderr
/// directly when `shouldPrintMessages`).
#[derive(Debug)]
pub struct RestoreModelResult {
    pub model: Option<Model>,
    pub fallback_message: Option<String>,
    /// `Restored model: {provider}/{id}` notice (upstream `chalk.dim`).
    pub restored_notice: Option<String>,
}

/// `restoreModelFromSession` (model-resolver.ts:657-726).
pub async fn restore_model_from_session(
    saved_provider: &str,
    saved_model_id: &str,
    current_model: Option<&Model>,
    model_runtime: &ModelRuntime,
) -> RestoreModelResult {
    let restored_model = model_runtime.get_model(saved_provider, saved_model_id);
    let has_configured_auth = restored_model
        .as_ref()
        .map(|m| model_runtime.has_configured_auth(&m.provider))
        .unwrap_or(false);
    let reason = if restored_model.is_none() {
        "model no longer exists"
    } else {
        "no auth configured"
    };

    if let Some(restored) = restored_model.filter(|_| has_configured_auth) {
        return RestoreModelResult {
            model: Some(restored),
            fallback_message: None,
            restored_notice: Some(format!("Restored model: {saved_provider}/{saved_model_id}")),
        };
    }

    if let Some(current) = current_model {
        return RestoreModelResult {
            model: Some(current.clone()),
            fallback_message: Some(format!(
                "Could not restore model {saved_provider}/{saved_model_id} ({reason}). Using {}/{}.",
                current.provider, current.id
            )),
            restored_notice: None,
        };
    }

    let available_models = model_runtime.get_available(None).await.unwrap_or_default();
    if !available_models.is_empty() {
        let mut fallback: Option<&Model> = None;
        for (provider, default_id) in DEFAULT_MODEL_PER_PROVIDER {
            if let Some(found) = available_models
                .iter()
                .find(|m| m.provider == provider && m.id == default_id)
            {
                fallback = Some(found);
                break;
            }
        }
        let fallback = fallback.unwrap_or(&available_models[0]);
        return RestoreModelResult {
            model: Some(fallback.clone()),
            fallback_message: Some(format!(
                "Could not restore model {saved_provider}/{saved_model_id} ({reason}). Using {}/{}.",
                fallback.provider, fallback.id
            )),
            restored_notice: None,
        };
    }

    RestoreModelResult {
        model: None,
        fallback_message: None,
        restored_notice: None,
    }
}

#[cfg(test)]
mod tests {
    //! Port of the pattern/scope/CLI-resolution test intent from
    //! `packages/coding-agent/test/model-resolver.test.ts` (fixture models
    //! replicated locally; the upstream catalog fixtures are T13).

    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rpi_ai::auth::credential_store::InMemoryCredentialStore;
    use rpi_ai::auth::helpers::env_api_key_auth;
    use rpi_ai::auth::types::ProviderAuth;
    use rpi_ai::models::{CreateProviderOptions, ProviderApi, create_provider};
    use rpi_ai::types::{ApiKind, InputModality, Model};

    use super::*;
    use crate::core::model_runtime::{CreateModelRuntimeOptions, ModelsPathInput};

    fn model(provider: &str, id: &str, name: &str, reasoning: bool) -> Model {
        Model {
            id: id.to_owned(),
            name: name.to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: provider.to_owned(),
            base_url: "https://example.com".to_owned(),
            reasoning,
            thinking_level_map: None,
            input: vec![InputModality::Text],
            input_limits: None,
            cost: Default::default(),
            prompt_cache: None,
            context_window: 200000,
            max_tokens: 8192,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        }
    }

    fn mock_models() -> Vec<Model> {
        vec![
            model("anthropic", "claude-sonnet-4-5", "Claude Sonnet 4.5", true),
            model("openai", "gpt-4o", "GPT-4o", false),
        ]
    }

    fn mock_openrouter_models() -> Vec<Model> {
        vec![
            model(
                "openrouter",
                "qwen/qwen3-coder:exacto",
                "Qwen3 Coder Exacto",
                true,
            ),
            model(
                "openrouter",
                "openai/gpt-4o:extended",
                "GPT-4o Extended",
                false,
            ),
        ]
    }

    fn all_models() -> Vec<Model> {
        let mut models = mock_models();
        models.extend(mock_openrouter_models());
        models
    }

    // ------------------------------------------------------------------
    // parseModelPattern
    // ------------------------------------------------------------------

    #[test]
    fn test_exact_match_returns_model_with_undefined_thinking_level() {
        let result = parse_model_pattern("claude-sonnet-4-5", &mock_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(result.thinking_level, None);
        assert_eq!(result.warning, None);
    }

    #[test]
    fn test_partial_match_returns_best_model_with_undefined_thinking_level() {
        let result = parse_model_pattern("sonnet", &mock_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(result.thinking_level, None);
    }

    #[test]
    fn test_no_match_returns_undefined_model_and_thinking_level() {
        let result = parse_model_pattern("nonexistent", &mock_models(), true);
        assert!(result.model.is_none());
        assert_eq!(result.thinking_level, None);
    }

    #[test]
    fn test_sonnet_high_returns_sonnet_with_high_thinking_level() {
        let result = parse_model_pattern("sonnet:high", &mock_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(result.thinking_level, Some(ThinkingLevel::High));
    }

    #[test]
    fn test_gpt_4o_medium_returns_gpt_4o_with_medium_thinking_level() {
        let result = parse_model_pattern("gpt-4o:medium", &mock_models(), true);
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("gpt-4o"));
        assert_eq!(result.thinking_level, Some(ThinkingLevel::Medium));
    }

    #[test]
    fn test_all_valid_thinking_levels_work() {
        for (suffix, level) in [
            ("off", ThinkingLevel::Off),
            ("minimal", ThinkingLevel::Minimal),
            ("low", ThinkingLevel::Low),
            ("medium", ThinkingLevel::Medium),
            ("high", ThinkingLevel::High),
            ("xhigh", ThinkingLevel::Xhigh),
            ("max", ThinkingLevel::Max),
        ] {
            let result = parse_model_pattern(&format!("sonnet:{suffix}"), &mock_models(), true);
            assert_eq!(result.thinking_level, Some(level), "suffix {suffix}");
        }
    }

    #[test]
    fn test_sonnet_random_returns_sonnet_with_undefined_thinking_level_and_warning() {
        let result = parse_model_pattern("sonnet:random", &mock_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(result.thinking_level, None);
        assert_eq!(
            result.warning.as_deref(),
            Some(
                "Invalid thinking level \"random\" in pattern \"sonnet:random\". Using default instead."
            )
        );
    }

    #[test]
    fn test_gpt_4o_invalid_returns_gpt_4o_with_undefined_thinking_level_and_warning() {
        let result = parse_model_pattern("gpt-4o:invalid", &mock_models(), true);
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("gpt-4o"));
        assert_eq!(result.thinking_level, None);
        assert!(result.warning.is_some());
    }

    #[test]
    fn test_qwen3_coder_exacto_matches_the_model_with_undefined_thinking_level() {
        let result = parse_model_pattern("qwen3-coder:exacto", &all_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("qwen/qwen3-coder:exacto")
        );
        assert_eq!(result.thinking_level, None);
    }

    #[test]
    fn test_openrouter_qwen_qwen3_coder_exacto_matches_with_provider_prefix() {
        let result = parse_model_pattern("openrouter/qwen/qwen3-coder:exacto", &all_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("qwen/qwen3-coder:exacto")
        );
        assert_eq!(result.thinking_level, None);
    }

    #[test]
    fn test_qwen3_coder_exacto_high_matches_model_with_high_thinking_level() {
        let result = parse_model_pattern("qwen3-coder:exacto:high", &all_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("qwen/qwen3-coder:exacto")
        );
        assert_eq!(result.thinking_level, Some(ThinkingLevel::High));
    }

    #[test]
    fn test_openrouter_qwen_qwen3_coder_exacto_high_matches_with_provider_and_thinking_level() {
        let result = parse_model_pattern(
            "openrouter/qwen/qwen3-coder:exacto:high",
            &all_models(),
            true,
        );
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("qwen/qwen3-coder:exacto")
        );
        assert_eq!(result.thinking_level, Some(ThinkingLevel::High));
    }

    #[test]
    fn test_gpt_4o_extended_matches_the_extended_model_with_undefined_thinking_level() {
        let result = parse_model_pattern("gpt-4o:extended", &all_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("openai/gpt-4o:extended")
        );
        assert_eq!(result.thinking_level, None);
    }

    #[test]
    fn test_qwen3_coder_exacto_random_returns_model_with_undefined_thinking_level_and_warning() {
        let result = parse_model_pattern("qwen3-coder:exacto:random", &all_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("qwen/qwen3-coder:exacto")
        );
        assert_eq!(result.thinking_level, None);
        assert!(result.warning.is_some());
    }

    #[test]
    fn test_qwen3_coder_exacto_high_random_returns_model_with_warning() {
        let result = parse_model_pattern("qwen3-coder:exacto:high:random", &all_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("qwen/qwen3-coder:exacto")
        );
        assert_eq!(result.thinking_level, None);
        assert!(result.warning.is_some());
    }

    #[test]
    fn test_empty_pattern_matches_via_partial_matching() {
        // `"".toLowerCase().includes` is always true upstream — partial match
        // against every model, best alias wins.
        let result = parse_model_pattern("", &mock_models(), true);
        assert!(result.model.is_some());
    }

    #[test]
    fn test_pattern_ending_with_colon_treats_empty_suffix_as_invalid() {
        let result = parse_model_pattern("sonnet:", &mock_models(), true);
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(result.thinking_level, None);
        assert!(result.warning.is_some());
    }

    #[test]
    fn test_strict_mode_rejects_invalid_thinking_suffix() {
        // CLI --model parsing: invalid suffix is treated as part of the id.
        let result = parse_model_pattern("sonnet:random", &mock_models(), false);
        assert!(result.model.is_none());
    }

    // ------------------------------------------------------------------
    // minimatch subset
    // ------------------------------------------------------------------

    #[test]
    fn test_minimatch_star_does_not_cross_slash() {
        assert!(minimatch_nocase("anthropic/claude-x", "anthropic/*"));
        assert!(!minimatch_nocase("openai/gpt-4o", "anthropic/*"));
        assert!(!minimatch_nocase("a/b/c", "a/*"));
        assert!(minimatch_nocase("a/b/c", "a/**"));
    }

    #[test]
    fn test_minimatch_many_stars_terminate_without_exponential_backtracking() {
        let value = "a".repeat(128);
        let pattern = format!("{}b", "*a".repeat(64));
        assert!(!minimatch_nocase(&value, &pattern));
        assert!(minimatch_nocase("a/x/a/y/a", "**/a/**/a/**"));
        assert!(!minimatch_nocase("a/x/a/y/b", "**/a/**/a/**/c"));
    }

    #[test]
    fn test_minimatch_substring_patterns_and_classes() {
        assert!(minimatch_nocase("claude-sonnet-4-5", "*sonnet*"));
        assert!(minimatch_nocase("CLAUDE-Sonnet-4-5", "*SONNET*"));
        assert!(minimatch_nocase("gpt-4o", "gpt-?o"));
        assert!(minimatch_nocase("gpt-4o", "gpt-[0-9]o"));
        assert!(!minimatch_nocase("gpt-xo", "gpt-[0-9]o"));
        assert!(minimatch_nocase("gpt-xo", "gpt-[!0-9]o"));
    }

    #[test]
    fn test_minimatch_path_separator_semantics() {
        // `?` / `[...]` never match `/` (node minimatch).
        assert!(!minimatch_nocase("a/b", "a?b"));
        assert!(!minimatch_nocase("a/b", "a[/]b"));
        assert!(!minimatch_nocase("a/b", "a[!x]b"));
        // `**` is a globstar only as a complete path segment; anywhere else
        // it collapses to `*` and cannot cross `/`.
        assert!(!minimatch_nocase("foo/bar", "foo**bar"));
        assert!(!minimatch_nocase("a/x/b", "a**b"));
        assert!(minimatch_nocase("axxb", "a**b"));
        // Globstar matches zero path segments: `a/**/b` ≡ `a/b` as well.
        assert!(minimatch_nocase("a/b", "a/**/b"));
        assert!(minimatch_nocase("a/x/b", "a/**/b"));
        assert!(minimatch_nocase("a/x/y/b", "a/**/b"));
    }

    /// #12926 (model-resolver.ts:292-299 @ 23b38e60): a lower rank wins the
    /// fuzzy match so a preset beats a draft/cache entry matching the same
    /// pattern.
    #[test]
    fn test_partial_match_prefers_the_lowest_rank() {
        let mut preset = model("llama.cpp", "qwen3.8", "Qwen3.8", true);
        preset.rank = Some(0);
        preset.label = Some("preset".to_owned());
        let mut draft = model("llama.cpp", "qwen3.8-draft", "Qwen3.8 Draft", true);
        draft.rank = Some(3);
        draft.label = Some("hf cache · draft for qwen3.8".to_owned());
        // Catalog order puts the draft first; rank still picks the preset.
        let models = vec![draft, preset];
        let result = parse_model_pattern("qwen3.8", &models, true);
        assert_eq!(
            result.model.as_ref().map(|m| m.id.as_str()),
            Some("qwen3.8")
        );
        assert_eq!(
            result.model.as_ref().and_then(|m| m.label.as_deref()),
            Some("preset")
        );
    }

    #[test]
    fn test_default_model_per_provider_covers_meta() {
        // `meta: "muse-spark-1.3"` (model-resolver.ts @ b73412a37, V15-15)
        // — the post-login auto-selection default for the Meta provider.
        assert_eq!(default_model_for_provider("meta"), Some("muse-spark-1.3"));
        assert_eq!(
            default_model_for_provider("kimi-coding"),
            Some("kimi-for-coding")
        );
        assert_eq!(default_model_for_provider("does-not-exist"), None);
        // Upstream-pin spot checks for defaults whose RETIRED predecessor
        // still exists in the catalog (so the catalog-existence test below
        // alone cannot catch a revert) — e.g. xai still lists grok-4.6
        // alongside the pinned grok-4.7 (1a584a7a5, upstream
        // model-resolver.test.ts "xai default tracks current model").
        assert_eq!(default_model_for_provider("xai"), Some("grok-4.7"));
        assert_eq!(
            default_model_for_provider("google-ai-ultra"),
            Some("gemini-4-hydrogen")
        );
        assert_eq!(
            default_model_for_provider("baseten"),
            Some("zai-org/GLM-5.3")
        );
        assert_eq!(
            default_model_for_provider("qwen-token-plan-individual"),
            Some("qwen3.8-max")
        );
        assert_eq!(
            default_model_for_provider("qwen-token-plan-individual-cn"),
            Some("qwen3.8-max")
        );
    }

    #[test]
    fn default_models_exist_in_the_builtin_catalog() {
        // Catalog-regen regression (V15-14): a default that the current
        // builtin catalog no longer carries silently falls through to
        // `provider_models[0]` after login (`unwrap_or(provider_models[0])`
        // above) — this pin caught exactly that in review (zai/zai-coding-cn
        // → glm-5.1, cerebras → zai-glm-4.7, xai → grok-4.5 after the
        // v0.86.1 regen retired them). Every default MUST resolve in the
        // catalog; the fallback must stay a never-taken safety net.
        let catalog = rpi_ai::generated::builtin_catalog().expect("builtin catalog");
        for (provider, default_id) in DEFAULT_MODEL_PER_PROVIDER {
            let Some(models) = catalog
                .providers()
                .iter()
                .find(|p| **p == provider)
                .map(|_| catalog.models(provider))
            else {
                panic!("default-model provider {provider:?} missing from the builtin catalog");
            };
            assert!(
                models.iter().any(|m| m.id == default_id),
                "default model {default_id:?} for provider {provider:?} not in the builtin \
                 catalog (regen retired it? update DEFAULT_MODEL_PER_PROVIDER)"
            );
        }
    }

    // ------------------------------------------------------------------
    // Runtime-backed resolution (scope / CLI / initial)
    // ------------------------------------------------------------------

    const TEST_ENV_KEY: &str = "RPI_TEST_MODEL_RESOLVER_KEY";

    async fn runtime_with_models(models: Vec<Model>) -> Arc<ModelRuntime> {
        runtime_with_provider("test-provider", models).await
    }

    async fn runtime_with_provider(provider_id: &str, models: Vec<Model>) -> Arc<ModelRuntime> {
        rpi_test_env::set_var(TEST_ENV_KEY, "test-key");
        let credentials: Arc<dyn rpi_ai::auth::types::CredentialStore> =
            Arc::new(InMemoryCredentialStore::new());
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: Some(credentials),
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        runtime
            .register_native_provider(create_provider(CreateProviderOptions {
                id: provider_id.to_owned(),
                name: None,
                base_url: None,
                headers: None,
                auth: ProviderAuth {
                    api_key: Some(Arc::new(env_api_key_auth("Test API key", &[TEST_ENV_KEY]))),
                    oauth: None,
                },
                models,
                api: ProviderApi::Single(Arc::new(
                    rpi_ai::api::openai_completions::OpenAiCompletions,
                )),
                ..Default::default()
            }))
            .await
            .expect("register provider");
        runtime
    }

    fn thinking_levels(pairs: &[(&str, ThinkingLevel)]) -> BTreeMap<String, ThinkingLevel> {
        pairs
            .iter()
            .map(|(key, level)| ((*key).to_owned(), *level))
            .collect()
    }

    fn test_model(id: &str) -> Model {
        model("test-provider", id, id, false)
    }

    #[tokio::test]
    async fn test_resolve_model_scope_glob_and_diagnostics() {
        let runtime = runtime_with_models(vec![
            test_model("alpha-1"),
            test_model("alpha-2"),
            test_model("beta-1"),
        ])
        .await;
        let result = resolve_model_scope_with_diagnostics(
            &[
                "alpha-*".to_owned(),
                "gamma-*".to_owned(),
                "beta-1:bogus".to_owned(),
            ],
            &runtime,
        )
        .await;
        let ids: Vec<&str> = result
            .scoped_models
            .iter()
            .map(|sm| sm.model.id.as_str())
            .collect();
        assert_eq!(ids, vec!["alpha-1", "alpha-2", "beta-1"]);
        assert_eq!(result.diagnostics.len(), 2);
        assert_eq!(result.diagnostics[0].code, "no-match");
        assert_eq!(
            result.diagnostics[0].message,
            "No models match pattern \"gamma-*\""
        );
        assert_eq!(result.diagnostics[1].code, "invalid-thinking-level");
    }

    #[tokio::test]
    async fn test_resolve_model_scope_glob_thinking_suffix() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("alpha-2")]).await;
        let result =
            resolve_model_scope_with_diagnostics(&["test-provider/*:high".to_owned()], &runtime)
                .await;
        assert_eq!(result.scoped_models.len(), 2);
        assert!(
            result
                .scoped_models
                .iter()
                .all(|sm| sm.thinking_level == Some(ThinkingLevel::High))
        );
    }

    #[tokio::test]
    async fn test_resolve_cli_model_provider_id_without_provider_flag() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("test-provider/alpha-1"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("alpha-1"));
        assert!(result.error.is_none());
    }

    #[test]
    fn exact_provider_prefix_prefers_the_named_model_over_a_raw_slash_id() {
        let models = vec![
            model("provider-a", "model", "Named", false),
            model("provider-b", "provider-a/model", "Raw slash id", false),
        ];
        let resolved = find_exact_model_reference_match("provider-a/model", &models)
            .expect("named provider match");
        assert_eq!(resolved.provider, "provider-a");
        assert_eq!(resolved.id, "model");
    }

    #[test]
    fn provider_prefix_matching_prefers_the_longest_id_with_slashes() {
        let models = vec![
            model("llama=http:", "other", "Other", false),
            model(
                "llama=http://host:10800",
                "unsloth/qwen-gguf:BF16",
                "Qwen",
                false,
            ),
        ];
        let (provider, model_id) =
            split_provider_prefix("llama=http://host:10800/unsloth/qwen-gguf:BF16", &models)
                .expect("provider prefix");
        assert_eq!(provider, "llama=http://host:10800");
        assert_eq!(model_id, "unsloth/qwen-gguf:BF16");
        let matches =
            exact_reference_candidates("llama=http://host:10800/unsloth/qwen-gguf:BF16", &models);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "Qwen");
    }

    #[tokio::test]
    async fn test_resolve_cli_model_fuzzy_within_explicit_provider() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("beta-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: Some("test-provider"),
            cli_model: Some("alph"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("alpha-1"));
    }

    #[tokio::test]
    async fn test_resolve_cli_model_supports_pattern_thinking_shorthand() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("alpha-1:high"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("alpha-1"));
        assert_eq!(result.thinking_level, Some(ThinkingLevel::High));
    }

    #[tokio::test]
    async fn test_resolve_cli_model_invalid_suffix_treated_as_raw_id() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("alpha-1:random"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert!(result.model.is_none());
        assert_eq!(
            result.error.as_deref(),
            Some("Model \"alpha-1:random\" not found. Use --list-models to see available models.")
        );
    }

    #[tokio::test]
    async fn test_resolve_cli_model_unknown_provider_is_error() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: Some("nope"),
            cli_model: Some("alpha-1"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert!(result.model.is_none());
        assert_eq!(
            result.error.as_deref(),
            Some("Unknown provider \"nope\". Use --list-models to see available providers/models.")
        );
    }

    #[tokio::test]
    async fn test_resolve_cli_model_custom_model_id_fallback_with_warning() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: Some("test-provider"),
            cli_model: Some("custom-model:high"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        let model = result.model.expect("fallback model");
        assert_eq!(model.id, "custom-model");
        assert!(model.reasoning);
        assert_eq!(result.thinking_level, Some(ThinkingLevel::High));
        assert_eq!(
            result.warning.as_deref(),
            Some(
                "Model \"custom-model\" not found for provider \"test-provider\". Using custom model id."
            )
        );
    }

    #[tokio::test]
    async fn test_resolve_cli_model_explicit_thinking_keeps_suffix_in_id() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: Some("test-provider"),
            cli_model: Some("custom-model:high"),
            cli_thinking: Some(ThinkingLevel::Low),
            model_runtime: &runtime,
        });
        let model = result.model.expect("fallback model");
        assert_eq!(model.id, "custom-model:high");
        assert_eq!(result.thinking_level, None);
    }

    #[tokio::test]
    async fn test_resolve_cli_model_no_models_is_error() {
        let runtime = runtime_with_models(Vec::new()).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("anything"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        // The built-in catalog is always seeded (model-runtime.ts:181-190),
        // so the unmatched-model branch applies (model-resolver.ts:603);
        // the "No models available" branch is unreachable with built-ins.
        assert_eq!(
            result.error.as_deref(),
            Some("Model \"anything\" not found. Use --list-models to see available models.")
        );
    }

    #[tokio::test]
    async fn test_find_initial_model_cli_priority() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("beta-1")]).await;
        // `--model`/`--provider` resolution is upstream `main.ts`'s seam: the
        // resolver returns `medium` for this rpi-only step and does not
        // consult `modelThinkingLevels` (the real CLI thinking travels
        // through `createAgentSessionOptions`).
        let per_model = thinking_levels(&[("test-provider/beta-1", ThinkingLevel::Low)]);
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: Some("test-provider"),
            cli_model: Some("beta-1"),
            scoped_models: &[],
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&per_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("beta-1"));
        assert_eq!(result.thinking_level, DEFAULT_THINKING_LEVEL);
    }

    #[tokio::test]
    async fn test_find_initial_model_scoped_first_when_not_continuing() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("beta-1")]).await;
        let scoped = vec![ScopedModel {
            model: test_model("beta-1"),
            thinking_level: Some(ThinkingLevel::High),
        }];
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &scoped,
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: None,
            model_thinking_levels: None,
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("beta-1"));
        assert_eq!(result.thinking_level, ThinkingLevel::High);
    }

    #[tokio::test]
    async fn test_find_initial_model_saved_default_and_first_available() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("beta-1")]).await;
        // Saved default wins.
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: true,
            default_provider: Some("test-provider"),
            default_model_id: Some("beta-1"),
            default_thinking_level: Some(ThinkingLevel::Low),
            model_thinking_levels: None,
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("beta-1"));
        assert_eq!(result.thinking_level, ThinkingLevel::Low);

        // Unknown saved default → first available.
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: true,
            default_provider: Some("test-provider"),
            default_model_id: Some("nonexistent"),
            default_thinking_level: None,
            model_thinking_levels: None,
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("alpha-1"));
    }

    #[tokio::test]
    async fn test_find_initial_model_ignores_unauthenticated_saved_default() {
        // A dedicated never-set env var keeps this test race-free against the
        // parallel tests that set TEST_ENV_KEY.
        const UNSET_ENV_KEY: &str = "RPI_TEST_MODEL_RESOLVER_KEY_UNSET";
        rpi_test_env::remove_var(UNSET_ENV_KEY);
        let credentials: Arc<dyn rpi_ai::auth::types::CredentialStore> =
            Arc::new(InMemoryCredentialStore::new());
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: Some(credentials),
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        runtime
            .register_native_provider(create_provider(CreateProviderOptions {
                id: "test-provider".to_owned(),
                name: None,
                base_url: None,
                headers: None,
                auth: ProviderAuth {
                    api_key: Some(Arc::new(env_api_key_auth("Test API key", &[UNSET_ENV_KEY]))),
                    oauth: None,
                },
                models: vec![test_model("alpha-1")],
                api: ProviderApi::Single(Arc::new(
                    rpi_ai::api::openai_completions::OpenAiCompletions,
                )),
                ..Default::default()
            }))
            .await
            .expect("register provider");
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: false,
            default_provider: Some("test-provider"),
            default_model_id: Some("alpha-1"),
            default_thinking_level: None,
            model_thinking_levels: None,
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert!(result.model.is_none());
    }

    // ------------------------------------------------------------------
    // Initial thinking level (issue #72 / V18-07)
    //
    // Upstream anchors: `sdk.ts:253-278` (CLI > resumed entry > per-model >
    // global > medium; a resumed branch without a thinking entry goes
    // straight to global) and `model-resolver.ts:543-610` (scoped and
    // saved-default prefer the per-model entry; provider defaults and the
    // first available model stay at `DEFAULT_THINKING_LEVEL`).
    // ------------------------------------------------------------------

    #[test]
    fn test_resolve_initial_thinking_precedence_matrix() {
        // CLI wins over a resumed entry, the per-model override and global.
        for resumed in [
            ResumedThinking::NotResumed,
            ResumedThinking::Missing,
            ResumedThinking::Present(ThinkingLevel::Low),
        ] {
            assert_eq!(
                resolve_initial_thinking(ThinkingInputs {
                    cli: Some(ThinkingLevel::High),
                    resumed,
                    per_model: Some(ThinkingLevel::Minimal),
                    global: Some(ThinkingLevel::Max),
                }),
                ThinkingLevel::High,
                "CLI must win for {resumed:?}"
            );
        }

        // A resumed entry present wins over per-model and global.
        assert_eq!(
            resolve_initial_thinking(ThinkingInputs {
                cli: None,
                resumed: ResumedThinking::Present(ThinkingLevel::Minimal),
                per_model: Some(ThinkingLevel::Low),
                global: Some(ThinkingLevel::Max),
            }),
            ThinkingLevel::Minimal
        );

        // No resumed session (fresh start / `/new`): per-model then global.
        assert_eq!(
            resolve_initial_thinking(ThinkingInputs {
                cli: None,
                resumed: ResumedThinking::NotResumed,
                per_model: Some(ThinkingLevel::Low),
                global: Some(ThinkingLevel::High),
            }),
            ThinkingLevel::Low
        );
        assert_eq!(
            resolve_initial_thinking(ThinkingInputs {
                cli: None,
                resumed: ResumedThinking::NotResumed,
                per_model: None,
                global: Some(ThinkingLevel::High),
            }),
            ThinkingLevel::High
        );

        // A resumed session without a thinking entry goes straight to the
        // global default: the per-model override is deliberately skipped.
        assert_eq!(
            resolve_initial_thinking(ThinkingInputs {
                cli: None,
                resumed: ResumedThinking::Missing,
                per_model: Some(ThinkingLevel::Low),
                global: Some(ThinkingLevel::High),
            }),
            ThinkingLevel::High
        );

        // Nothing configured anywhere → `medium`.
        for resumed in [ResumedThinking::NotResumed, ResumedThinking::Missing] {
            assert_eq!(
                resolve_initial_thinking(ThinkingInputs {
                    cli: None,
                    resumed,
                    per_model: None,
                    global: None,
                }),
                DEFAULT_THINKING_LEVEL
            );
        }
    }

    #[tokio::test]
    async fn test_find_initial_model_scoped_per_model_and_explicit_precedence() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let per_model = thinking_levels(&[("test-provider/alpha-1", ThinkingLevel::Low)]);

        // Scoped model without an explicit level: per-model beats global.
        let scoped = vec![ScopedModel {
            model: test_model("alpha-1"),
            thinking_level: None,
        }];
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &scoped,
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&per_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.thinking_level, ThinkingLevel::Low);

        // An explicit scoped level (pattern suffix) still wins.
        let scoped = vec![ScopedModel {
            model: test_model("alpha-1"),
            thinking_level: Some(ThinkingLevel::Medium),
        }];
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &scoped,
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&per_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.thinking_level, ThinkingLevel::Medium);

        // No per-model entry → global, then medium.
        let empty = thinking_levels(&[]);
        let scoped = vec![ScopedModel {
            model: test_model("alpha-1"),
            thinking_level: None,
        }];
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &scoped,
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&empty),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.thinking_level, ThinkingLevel::High);
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &scoped,
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: None,
            model_thinking_levels: None,
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.thinking_level, DEFAULT_THINKING_LEVEL);
    }

    #[tokio::test]
    async fn test_find_initial_model_saved_default_per_model_then_global() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("beta-1")]).await;
        let per_model = thinking_levels(&[("test-provider/beta-1", ThinkingLevel::Low)]);

        // Saved default: per-model beats global.
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: true,
            default_provider: Some("test-provider"),
            default_model_id: Some("beta-1"),
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&per_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("beta-1"));
        assert_eq!(result.thinking_level, ThinkingLevel::Low);

        // The per-model entry is keyed by the saved default: another model's
        // entry must not leak into this selection.
        let other_model = thinking_levels(&[("test-provider/alpha-1", ThinkingLevel::Minimal)]);
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: true,
            default_provider: Some("test-provider"),
            default_model_id: Some("beta-1"),
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&other_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.thinking_level, ThinkingLevel::High);

        // No global either → medium.
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: true,
            default_provider: Some("test-provider"),
            default_model_id: Some("beta-1"),
            default_thinking_level: None,
            model_thinking_levels: Some(&other_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.thinking_level, DEFAULT_THINKING_LEVEL);
    }

    #[tokio::test]
    async fn test_find_initial_model_provider_default_and_first_available_stay_medium() {
        // Negative parity: the provider-default and first-available branches
        // do not consult `modelThinkingLevels` upstream.
        let runtime = runtime_with_provider(
            "deepseek",
            vec![model("deepseek", "deepseek-v4-pro", "DeepSeek", false)],
        )
        .await;
        let per_model = thinking_levels(&[("deepseek/deepseek-v4-pro", ThinkingLevel::Low)]);
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&per_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(
            result.model.map(|m| m.id).as_deref(),
            Some("deepseek-v4-pro")
        );
        assert_eq!(result.thinking_level, DEFAULT_THINKING_LEVEL);

        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let per_model = thinking_levels(&[("test-provider/alpha-1", ThinkingLevel::Low)]);
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            default_thinking_level: Some(ThinkingLevel::High),
            model_thinking_levels: Some(&per_model),
            model_runtime: &runtime,
        })
        .await
        .expect("no error");
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("alpha-1"));
        assert_eq!(result.thinking_level, DEFAULT_THINKING_LEVEL);
    }

    #[tokio::test]
    async fn test_restore_model_from_session_paths() {
        let runtime = runtime_with_models(vec![test_model("alpha-1"), test_model("beta-1")]).await;

        // Restored directly.
        let result = restore_model_from_session("test-provider", "beta-1", None, &runtime).await;
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("beta-1"));
        assert_eq!(
            result.restored_notice.as_deref(),
            Some("Restored model: test-provider/beta-1")
        );

        // Unknown saved model → current model fallback with message.
        let current = test_model("alpha-1");
        let result =
            restore_model_from_session("test-provider", "gone", Some(&current), &runtime).await;
        assert_eq!(result.model.map(|m| m.id).as_deref(), Some("alpha-1"));
        assert_eq!(
            result.fallback_message.as_deref(),
            Some(
                "Could not restore model test-provider/gone (model no longer exists). Using test-provider/alpha-1."
            )
        );
    }

    /// V17-01 R2.2.3 (upstream #9714): a session saved under the renamed
    /// provider id (`azure-openai-responses`) restores by fallback instead of
    /// hard-failing — the old id no longer has a catalog entry, so the model
    /// is reported as gone and another available model is used.
    #[tokio::test]
    async fn test_restore_falls_back_for_the_renamed_azure_provider() {
        let runtime = runtime_with_models(vec![test_model("alpha-1")]).await;
        let result =
            restore_model_from_session("azure-openai-responses", "gpt-5.4", None, &runtime).await;
        let model = result.model.expect("fallback model");
        assert_eq!(model.provider, "test-provider");
        assert_eq!(model.id, "alpha-1");
        let message = result.fallback_message.expect("fallback message");
        assert!(
            message.contains("azure-openai-responses/gpt-5.4")
                && message.contains("model no longer exists"),
            "{message}"
        );
        assert!(result.restored_notice.is_none());
    }

    // ------------------------------------------------------------------
    // --model exact ID ambiguity (R3.4.5, model-resolver.ts:469-502)
    // ------------------------------------------------------------------

    /// Registers two providers that each carry a model with the same bare id,
    /// with controllable auth state via env vars. The env-var mutations are
    /// serialized to prevent cross-test races (the workspace has no
    /// `serial_test`).
    async fn runtime_with_ambiguous_models(
        env_a: Option<&str>,
        env_b: Option<&str>,
    ) -> Arc<ModelRuntime> {
        // Serialize env-var-dependent tests with an async mutex so the lock
        // can be held across `.await` without clippy::await_holding_lock.
        static AMBIG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = AMBIG_LOCK.lock().await;
        if let Some(val) = env_a {
            rpi_test_env::set_var("RPI_TEST_AMBIG_A_KEY", val);
        } else {
            rpi_test_env::remove_var("RPI_TEST_AMBIG_A_KEY");
        }
        if let Some(val) = env_b {
            rpi_test_env::set_var("RPI_TEST_AMBIG_B_KEY", val);
        } else {
            rpi_test_env::remove_var("RPI_TEST_AMBIG_B_KEY");
        }
        let credentials: Arc<dyn rpi_ai::auth::types::CredentialStore> =
            Arc::new(InMemoryCredentialStore::new());
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: Some(credentials),
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        for (provider_id, env_key) in [
            ("provider-a", "RPI_TEST_AMBIG_A_KEY"),
            ("provider-b", "RPI_TEST_AMBIG_B_KEY"),
        ] {
            runtime
                .register_native_provider(create_provider(CreateProviderOptions {
                    id: provider_id.to_owned(),
                    name: None,
                    base_url: None,
                    headers: None,
                    auth: ProviderAuth {
                        api_key: Some(Arc::new(env_api_key_auth(
                            format!("{provider_id} API key"),
                            &[env_key],
                        ))),
                        oauth: None,
                    },
                    models: vec![model(provider_id, "shared-model", "Shared Model", false)],
                    api: ProviderApi::Single(Arc::new(
                        rpi_ai::api::openai_completions::OpenAiCompletions,
                    )),
                    ..Default::default()
                }))
                .await
                .expect("register provider");
        }
        // Trigger an availability refresh so `has_configured_auth` reflects
        // the current env state for the ambiguity check.
        let _ = runtime.get_available(None).await;
        runtime
    }

    /// Exact id across two providers, exactly one authenticated → resolve to
    /// the authenticated provider (model-resolver.ts:478-486).
    #[tokio::test]
    async fn test_ambiguous_exact_id_resolves_to_sole_authenticated_provider() {
        let runtime = runtime_with_ambiguous_models(Some("key-a"), None).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("shared-model"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        let resolved = result.model.expect("resolved to authenticated provider");
        assert_eq!(resolved.provider, "provider-a");
        assert_eq!(resolved.id, "shared-model");
        assert!(result.error.is_none());
    }

    /// d7f7e0dfe: scope keeps every provider entry for a duplicated bare id
    /// and emits an actionable ambiguity diagnostic instead of picking one.
    #[tokio::test]
    async fn test_scope_preserves_duplicate_provider_entries_with_diagnostic() {
        let runtime = runtime_with_ambiguous_models(Some("key-a"), Some("key-b")).await;
        let result =
            resolve_model_scope_with_diagnostics(&["shared-model:high".to_owned()], &runtime).await;
        assert_eq!(result.scoped_models.len(), 2);
        let providers: std::collections::BTreeSet<&str> = result
            .scoped_models
            .iter()
            .map(|scoped| scoped.model.provider.as_str())
            .collect();
        assert_eq!(
            providers,
            std::collections::BTreeSet::from(["provider-a", "provider-b"])
        );
        assert!(
            result
                .scoped_models
                .iter()
                .all(|scoped| scoped.thinking_level == Some(ThinkingLevel::High))
        );
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code, "ambiguous");
        assert!(result.diagnostics[0].message.contains("provider/id"));
    }

    /// Exact id across two providers, none authenticated → ambiguity error
    /// with "No matching provider is authenticated."
    /// (model-resolver.ts:492-494).
    #[tokio::test]
    async fn test_ambiguous_exact_id_zero_authenticated_is_error() {
        let runtime = runtime_with_ambiguous_models(None, None).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("shared-model"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert!(result.model.is_none());
        let error = result.error.expect("ambiguity error");
        assert!(
            error.contains("is ambiguous across providers"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("No matching provider is authenticated."),
            "unexpected authHint: {error}"
        );
        assert!(
            error.contains("provider-a/shared-model") && error.contains("provider-b/shared-model"),
            "must list both provider/model pairs: {error}"
        );
    }

    /// Exact id across two providers, both authenticated → ambiguity error
    /// with "More than one matching provider is authenticated."
    /// (model-resolver.ts:495).
    #[tokio::test]
    async fn test_ambiguous_exact_id_multiple_authenticated_is_error() {
        let runtime = runtime_with_ambiguous_models(Some("key-a"), Some("key-b")).await;
        let result = resolve_cli_model(ResolveCliModelOptions {
            cli_provider: None,
            cli_model: Some("shared-model"),
            cli_thinking: None,
            model_runtime: &runtime,
        });
        assert!(result.model.is_none());
        let error = result.error.expect("ambiguity error");
        assert!(
            error.contains("More than one matching provider is authenticated."),
            "unexpected authHint: {error}"
        );
    }
}
