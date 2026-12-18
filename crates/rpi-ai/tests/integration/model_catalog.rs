//! Built-in model catalog validation (T13 W4).
//!
//! Three layers:
//! 1. Integrity: every vendored `src/providers/data/*.json` matches the sha256
//!    recorded in the vendored `.manifest.json` (upstream `model-data.ts`).
//!    At refresh time the refresh script additionally byte-compares the
//!    vendored set against the throwaway upstream generation (V14-09 L2);
//!    the external/pi worktree itself stays unmodified (its data snapshot is
//!    git-ignored and goes stale after every pin bump, so it cannot be a
//!    test dependency).
//! 2. Provenance: the vendored file set matches the manifest's file map.
//! 3. Runtime shape: the parsed catalog (`rpi_ai::generated`) preserves
//!    provider set, model order, and every field of the vendored JSON.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rpi_ai::auth::{find_env_keys, get_env_api_key};
use rpi_ai::generated::{
    builtin_catalog, get_builtin_model, get_builtin_model_data_generated_at, get_builtin_models,
};
use rpi_ai::types::{InputModality, MaxTokensField, ModelCompat};
use rpi_ai::types::{ProviderEnv, ThinkingFormat};
use sha2::Digest;

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/providers/data")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn provider_files(dir: &std::path::Path) -> BTreeMap<String, PathBuf> {
    std::fs::read_dir(dir)
        .expect("read data dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .into_string()
                .expect("utf-8 name")
        })
        .filter(|name| name.ends_with(".json") && !name.starts_with('.'))
        .map(|name| (name.clone(), dir.join(name)))
        .collect()
}

#[test]
fn test_vendored_files_match_manifest_sha256() {
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir().join(".manifest.json")).expect("manifest"),
    )
    .expect("manifest json");
    let files = manifest["files"].as_object().expect("files");
    assert_eq!(files.len(), 44);
    for (name, hash) in files {
        let bytes = std::fs::read(data_dir().join(name)).expect("vendored file");
        assert_eq!(
            &sha256_hex(&bytes),
            hash.as_str().expect("hash string"),
            "sha256 mismatch for {name}"
        );
    }
}

/// Provenance: the vendored file set equals the manifest's file map (the
/// manifest travels with the vendored generation; its sha256s are pinned by
/// `test_vendored_files_match_manifest_sha256`).
#[test]
fn test_vendored_set_matches_manifest_file_map() {
    let vendored = provider_files(&data_dir());
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir().join(".manifest.json")).expect("manifest"),
    )
    .expect("manifest json");
    let files = manifest["files"].as_object().expect("files");
    let mut manifest_names: Vec<&str> = files.keys().map(|k| k.as_str()).collect();
    manifest_names.sort();
    let vendored_names: Vec<String> = vendored.keys().cloned().collect();
    assert_eq!(
        vendored_names, manifest_names,
        "vendored file set diverges from manifest"
    );
}

/// TS has a single `number` type; our typed cost fields are `f64` and
/// re-serialize integer JSON as `0.0`. Normalize every number to f64 so the
/// comparison is about field content, not int/float representation.
fn normalize_numbers(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Number(n) => serde_json::Value::from(n.as_f64().expect("finite")),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(normalize_numbers).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), normalize_numbers(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Gateway-passthrough keys the Radius public catalog carries on its entries
/// (`enabled` / `lab` / `providers` routing metadata and the newer `free`
/// flag from `{gateway}/v1/config`). Upstream TS spreads them into the Model
/// objects untyped (nothing consumes them); our typed [`Model`] drops them at
/// parse time — same intentional difference as the dynamic-path sanitize
/// (D-032, `radius_config.rs` header). Stripped here so the field-by-field
/// comparison stays exact for every declared field.
const RADIUS_PASSTHROUGH_KEYS: [&str; 4] = ["enabled", "free", "lab", "providers"];
/// The nested sibling of the passthrough keys: Radius image models carry
/// `cost.perImage` (`{default, bySize}` per-image pricing by output size,
/// first seen on the FLUX 3 family in the 2026-12-08 snapshot). Upstream's
/// `ModelCostSchema` (model-schema.ts) does not declare it — the Radius
/// image entries are a `structuredClone` of the gateway config — so nothing
/// consumes it and `ModelCost` does not carry it; stripped like the keys
/// above.
const RADIUS_PASSTHROUGH_COST_KEYS: [&str; 1] = ["perImage"];

/// Runtime shape: every model in every vendored provider JSON survives the
/// typed parse (`builtin_catalog`) and re-serialization field-for-field.
/// Since V14-09 the comparison source is the vendored JSON itself (the
/// external/pi mirror is git-ignored, stale after pin bumps, and absent on
/// fresh checkouts); byte-identity with the throwaway upstream generation is
/// established at refresh time by `refresh-model-catalog.sh` (sha256).
#[test]
fn test_catalog_field_by_field_roundtrip() {
    let catalog = builtin_catalog().expect("catalog parses");
    let vendored = provider_files(&data_dir());
    let mut total = 0usize;

    for (name, path) in &vendored {
        let provider = name.trim_end_matches(".json");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("vendored file"))
                .expect("vendored json");
        let groups = json.as_object().expect("groups");

        // Upstream flattenModelCatalog order: groups in file order, models in
        // group order (both key-sorted by the generator, schema v6
        // `type:id` composite keys).
        let expected: Vec<(&str, &serde_json::Value)> = groups
            .values()
            .flat_map(|group| {
                group
                    .as_object()
                    .expect("model group")
                    .values()
                    .map(|model| {
                        (
                            model
                                .get("id")
                                .and_then(|id| id.as_str())
                                .expect("model id"),
                            model,
                        )
                    })
            })
            .collect();

        let models = catalog.all_models(provider);
        assert_eq!(
            models.len(),
            expected.len(),
            "model count diverges for {provider}"
        );
        for (model, (expected_id, expected_value)) in models.iter().zip(&expected) {
            assert_eq!(
                model.id(),
                *expected_id,
                "model order diverges for {provider}"
            );
            assert_eq!(model.provider(), provider);
            let mut expected_value = (*expected_value).clone();
            if provider == "radius"
                && let serde_json::Value::Object(map) = &mut expected_value
            {
                for key in RADIUS_PASSTHROUGH_KEYS {
                    map.remove(key);
                }
                if let Some(cost) = map
                    .get_mut("cost")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    for key in RADIUS_PASSTHROUGH_COST_KEYS {
                        cost.remove(key);
                    }
                }
                // `pi-messages` reads back as `rpi-messages` (the de-pi
                // brand rename, `normalize_api_kind`; radius is the only
                // catalog provider on that API).
                if map.get("api") == Some(&serde_json::Value::String("pi-messages".to_owned())) {
                    map.insert(
                        "api".to_owned(),
                        serde_json::Value::String("rpi-messages".to_owned()),
                    );
                }
            }
            // Schema v6 emits an explicit `"type":"chat"` on every chat
            // entry; rpi's typed chat [`Model`] has no type field (chat is
            // the default and upstream `type?: "chat"` is optional) and
            // drops the tag on parse. Semantically identical — normalized
            // here; image/classifier keep their `type`.
            if let serde_json::Value::Object(map) = &mut expected_value
                && map.get("type") == Some(&serde_json::Value::String("chat".to_owned()))
            {
                map.remove("type");
            }
            let actual = normalize_numbers(&serde_json::to_value(model).expect("serialize model"));
            assert_eq!(
                &actual,
                &normalize_numbers(&expected_value),
                "field-level divergence for {provider}:{expected_id}"
            );
            total += 1;
        }
    }
    // v1.10.0 generator @ 23b38e60, snapshot 2026-12-18T01:01:09.025Z:
    // 1707 chat + 90 image + 119 classifier entries.
    assert_eq!(total, 1916);
}

/// FR-E R2 (V14-09): every `compat` key present in the vendored JSON must
/// survive a `ModelCompat` parse → re-serialize roundtrip. `ModelCompat` has
/// no `deny_unknown_fields`, so an upstream compat key that was not landed
/// in the struct would otherwise be silently dropped at parse time instead
/// of failing loudly.
#[test]
fn test_compat_keys_roundtrip_without_loss() {
    let mut total = 0usize;
    for (name, path) in provider_files(&data_dir()) {
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("vendored file"))
                .expect("vendored json");
        let groups = json.as_object().expect("groups");
        for group in groups.values() {
            for (id, model) in group.as_object().expect("model group") {
                let Some(raw_compat) = model.get("compat") else {
                    continue;
                };
                let compat: ModelCompat =
                    serde_json::from_value(raw_compat.clone()).expect("parse compat");
                let roundtripped = serde_json::to_value(&compat).expect("serialize compat");
                let out = roundtripped.as_object().expect("compat object");
                for key in raw_compat.as_object().expect("compat object").keys() {
                    assert!(
                        out.contains_key(key),
                        "compat key `{key}` lost in roundtrip for {name}:{id} — un-landed upstream compat field?"
                    );
                }
                total += 1;
            }
        }
    }
    assert!(total > 0, "no compat objects found in vendored catalog");
}

#[test]
fn test_catalog_accessors_and_generated_at() {
    // Every registry provider with a catalog entry yields models; classifier-
    // only providers (typesafe) have no chat models but carry schema-v6
    // entries (V16-07 wired their spec + system-one adapter).
    for spec in rpi_ai::providers::BUILTIN_PROVIDERS {
        if spec.in_catalog {
            assert!(
                !get_builtin_models(spec.id).is_empty()
                    || !rpi_ai::generated::get_builtin_all_models(spec.id).is_empty(),
                "{}",
                spec.id
            );
        }
    }
    // Pinned to the vendored .manifest.json generatedAt
    // (2026-12-18T01:01:09.025Z); update on catalog refresh.
    assert_eq!(
        get_builtin_model_data_generated_at(),
        Some(1_797_555_669_025)
    );
}

/// V18-01 R2.1: required v1.4.0 catalog walk. Values come from the
/// 2026-11-28 snapshot produced by the pinned generator, not hand-edited JSON.
#[test]
fn test_v18_required_catalog_walk() {
    let copilot = get_model("github-copilot", "gpt-6.1-sol");
    assert_eq!(copilot.api.as_str(), "openai-responses");
    assert_eq!(copilot.context_window, 1_050_000);
    assert_eq!(copilot.max_tokens, 128_000);

    let nvidia = get_model("nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b");
    assert_eq!(nvidia.context_window, 1_048_576);

    let xiaomi = get_model("xiaomi", "mimo-v2.6-pro");
    let map = xiaomi.thinking_level_map.as_ref().expect("Xiaomi map");
    assert_eq!(
        map.get(&rpi_ai::types::ModelThinkingLevel::Off),
        Some(&Some("off".to_owned()))
    );
    assert_eq!(
        map.get(&rpi_ai::types::ModelThinkingLevel::Minimal),
        Some(&None)
    );
    assert_eq!(
        map.get(&rpi_ai::types::ModelThinkingLevel::High),
        Some(&Some("high".to_owned()))
    );

    let minimax = get_model("minimax", "MiniMax-M3.1-Flash");
    assert_eq!(minimax.api.as_str(), "anthropic-messages");
    assert_eq!(minimax.context_window, 1_000_000);
    assert!(
        get_builtin_model("minimax", "MiniMax-M2.5").is_none(),
        "old MiniMax models stay hidden after d2e7d8b7c"
    );

    for id in ["grok-4.3", "grok-4.5"] {
        let grok = get_model("xai", id);
        let map = grok.thinking_level_map.as_ref().expect("Grok map");
        assert_eq!(
            map.get(&rpi_ai::types::ModelThinkingLevel::Xhigh),
            Some(&Some("xhigh".to_owned())),
            "{id} must expose xhigh after fbc456d82"
        );
    }

    let codex = get_model("openai-codex", "gpt-6.1-sol");
    assert_eq!(codex.context_window, 500_000);
    assert_eq!(codex.max_tokens, 128_000);
    assert!(
        get_builtin_model("openai-codex", "gpt-5.5").is_none(),
        "ChatGPT-rejected models stay removed after fdce48eb4"
    );
}

/// V111-01 R2-A01: required v1.10.0 catalog walk, generated from the pinned
/// generator (2026-12-18T01:01:09.025Z snapshot) rather than hand-edited JSON.
#[test]
fn test_v111_required_catalog_walk() {
    use rpi_ai::types::{ModelThinkingLevel, ThinkingFormat, ThinkingTokenBudgetField};

    // gpt-6.3-astra: long-context tiers, tool search, additional tools,
    // mid-conversation effort, and `off` unsupported.
    let astra = get_model("openai", "gpt-6.3-astra");
    assert_eq!(astra.api.as_str(), "openai-responses");
    assert_eq!(astra.cost.rates.input, 8.0);
    assert_eq!(astra.cost.rates.output, 40.0);
    assert_eq!(astra.cost.rates.cache_read, 0.4);
    assert_eq!(astra.cost.rates.cache_write, 10.0);
    let tiers = astra.cost.tiers.as_ref().expect("astra long-context tier");
    assert_eq!(tiers.len(), 1);
    assert_eq!(tiers[0].input_tokens_above, 272_000);
    assert_eq!(tiers[0].rates.input, 16.0);
    assert_eq!(tiers[0].rates.output, 60.0);
    assert_eq!(tiers[0].rates.cache_read, 0.8);
    assert_eq!(tiers[0].rates.cache_write, 20.0);
    let compat = astra.compat.as_ref().expect("astra compat");
    assert_eq!(compat.supports_tool_search, Some(true));
    assert_eq!(compat.supports_additional_tools, Some(true));
    assert_eq!(compat.supports_mid_convo_effort, Some(true));
    let map = astra
        .thinking_level_map
        .as_ref()
        .expect("astra thinking map");
    assert_eq!(map.get(&ModelThinkingLevel::Off), Some(&None));
    assert_eq!(map.get(&ModelThinkingLevel::Minimal), Some(&None));
    let codex_astra = get_model("openai-codex", "gpt-6.3-astra");
    assert_eq!(codex_astra.context_window, 272_000);
    assert_eq!(codex_astra.max_tokens, 128_000);

    // google-ai-ultra.json: four zero-cost 1M/64K models embedded in the
    // catalog but never registered in `builtin_providers()`.
    let ultra = rpi_ai::generated::get_builtin_models("google-ai-ultra");
    assert_eq!(ultra.len(), 4);
    for id in [
        "gemini-3.5-flash-lite",
        "gemini-4-carbon",
        "gemini-4-hydrogen",
        "gemini-4-neon",
    ] {
        let model = get_model("google-ai-ultra", id);
        assert_eq!(model.api.as_str(), "google-interactions");
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_tokens, 65_536);
        assert_eq!(model.cost.rates.input, 0.0);
        assert_eq!(model.cost.rates.output, 0.0);
        let limits = model.input_limits.expect("input limits");
        assert_eq!(limits.max_request_bytes, Some(104_857_600));
        let images = limits.images.expect("image limits");
        assert_eq!(images.max_per_request, Some(3600));
    }
    assert!(
        rpi_ai::providers::builtin_providers()
            .iter()
            .all(|provider| provider.id() != "google-ai-ultra"),
        "google-ai-ultra must not join builtin_providers()"
    );

    // deepseek mid-conversation system message flip.
    assert_eq!(
        get_model("deepseek", "deepseek-flash")
            .compat
            .as_ref()
            .and_then(|compat| compat.supports_mid_convo_system_messages),
        Some(true)
    );
    assert_eq!(
        get_model("deepseek", "deepseek-v4-pro")
            .compat
            .as_ref()
            .and_then(|compat| compat.supports_mid_convo_system_messages),
        None
    );

    // groq: strict mode off for every model.
    for model in rpi_ai::generated::get_builtin_models("groq") {
        assert_eq!(
            model
                .compat
                .as_ref()
                .and_then(|compat| compat.supports_strict_mode),
            Some(false),
            "{} must disable strict mode",
            model.id
        );
    }

    // qwen-token-plan*: toggle models keep no `off: null` restriction; the
    // toggle-only qwen3.6/qwen3.7 models carry `thinking_budget`.
    for provider in [
        "qwen-token-plan",
        "qwen-token-plan-cn",
        "qwen-token-plan-individual",
        "qwen-token-plan-individual-cn",
    ] {
        for id in ["qwen3.8-max", "deepseek-v4.1-flash"] {
            let model = get_model(provider, id);
            let map = model.thinking_level_map.as_ref().expect("thinking map");
            assert!(
                !map.contains_key(&ModelThinkingLevel::Off),
                "{provider}/{id} must drop the off:null entry"
            );
            assert_eq!(
                model
                    .compat
                    .as_ref()
                    .and_then(|compat| compat.thinking_format),
                Some(ThinkingFormat::Qwen)
            );
        }
        for id in ["qwen3.6-flash", "qwen3.7-max"] {
            let model = get_model(provider, id);
            assert!(model.thinking_level_map.is_none(), "{provider}/{id}");
            assert_eq!(
                model
                    .compat
                    .as_ref()
                    .and_then(|compat| compat.thinking_token_budget_field),
                Some(ThinkingTokenBudgetField::ThinkingBudget),
                "{provider}/{id}"
            );
        }
    }
    for provider in ["qwen-token-plan", "qwen-token-plan-cn"] {
        let model = get_model(provider, "kimi-k3.1-pro");
        let map = model.thinking_level_map.as_ref().expect("thinking map");
        assert!(!map.contains_key(&ModelThinkingLevel::Off), "{provider}");
    }

    // baseten: five System One decision classifiers (no chat models).
    let baseten_classifiers = rpi_ai::generated::get_builtin_classifier_models("baseten");
    assert_eq!(baseten_classifiers.len(), 5);
    for model in &baseten_classifiers {
        assert_eq!(model.api.as_str(), "typesafe-system-one");
    }
    let decision_ids: Vec<&str> = baseten_classifiers.iter().map(|m| m.id.as_str()).collect();
    for id in [
        "decision-models/baseten-bison-latest",
        "decision-models/baseten-groundhog-latest",
        "decision-models/baseten-elephant-9b-latest",
        "decision-models/baseten-mammoth-27b-latest",
        "decision-models/baseten-joey-2b-latest",
    ] {
        assert!(decision_ids.contains(&id), "missing {id}");
    }

    // opencode/opencode-go: new decision classifiers; Zen jev-1.13* is now
    // image-capable at 64K context.
    for provider in ["opencode", "opencode-go"] {
        for id in ["jev-1.14", "gemini-decision-1", "gpt-6-luna-decision"] {
            let model = rpi_ai::generated::get_builtin_classifier_models(provider)
                .into_iter()
                .find(|model| model.id == id)
                .unwrap_or_else(|| panic!("{provider}/{id} classifier missing"));
            assert_eq!(model.api.as_str(), "typesafe-system-one");
        }
    }
    for id in ["jev-1.13", "jev-1.13-free"] {
        let model = rpi_ai::generated::get_builtin_classifier_models("opencode")
            .into_iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("opencode/{id} classifier missing"));
        assert_eq!(model.context_window, 64_000);
        assert_eq!(model.input, vec![InputModality::Text, InputModality::Image]);
    }

    // openrouter: image models split across the two image APIs.
    let openrouter_images = rpi_ai::generated::get_builtin_image_models("openrouter");
    assert!(
        openrouter_images
            .iter()
            .any(|model| model.api.as_str() == "openrouter-images")
    );
    assert!(
        openrouter_images
            .iter()
            .any(|model| model.api.as_str() == "openrouter-chat-images")
    );
    assert!(
        openrouter_images
            .iter()
            .find(|model| model.id == "google/gemini-3-pro-image")
            .is_some_and(|model| model.api.as_str() == "openrouter-chat-images")
    );
    assert!(
        openrouter_images
            .iter()
            .find(|model| model.id == "black-forest-labs/flux.2-flex")
            .is_some_and(|model| model.api.as_str() == "openrouter-images")
    );
}

/// V19-01 R2-A01: required v1.5.2 catalog walk, generated from the pinned
/// provider definitions and models.dev v2 inputs rather than hand-edited JSON.
#[test]
fn test_v19_required_catalog_walk() {
    let terra = get_model("openai", "gpt-6.1-terra");
    assert_eq!(terra.api.as_str(), "openai-responses");
    assert_eq!(terra.cost.rates.input, 1.0);
    assert_eq!(terra.cost.rates.output, 5.0);

    let fable = get_model("anthropic", "claude-fable-5-2");
    assert_eq!(fable.api.as_str(), "anthropic-messages");
    assert_eq!(fable.context_window, 1_000_000);
    assert!(fable.reasoning);

    let azure = get_model("azure", "gpt-6.1-sol");
    assert_eq!(azure.context_window, 1_050_000);
    let tiers = azure.cost.tiers.as_ref().expect("Azure long-context tier");
    assert_eq!(tiers.len(), 1);
    assert_eq!(tiers[0].input_tokens_above, 272_000);
    assert_eq!(tiers[0].rates.input, 4.0);
    assert_eq!(tiers[0].rates.output, 15.0);
    assert_eq!(tiers[0].rates.cache_read, 0.2);
    assert_eq!(tiers[0].rates.cache_write, 5.0);

    let individual = get_builtin_models("qwen-token-plan-individual-cn");
    // v1.7.0 (#11773): 13 models after qwen4-max replaces -preview and
    // deepseek-v4.1-flash/-1017 join.
    assert_eq!(individual.len(), 13);
    assert!(individual.iter().any(|model| model.id == "glm-5.3"));

    assert!(get_builtin_model("openai", "gpt-4o-realtime-preview").is_none());
    assert!(get_builtin_model("openrouter", "openai/gpt-image-1").is_none());
    // The 2026-12-08 snapshot retired the `gpt-image-1` / `gpt-image-1-mini`
    // image ids; the FLUX 3.1 image entry joined the same month.
    assert!(
        rpi_ai::generated::get_builtin_image_models("openrouter")
            .iter()
            .any(|model| model.id == "black-forest-labs/flux-3-1-image")
    );
}

#[test]
fn test_v19_provider_request_metadata() {
    for id in ["gpt-5.4", "gpt-5.5"] {
        let model = get_model("openai", id);
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(compat.supports_mid_convo_system_messages, Some(true));
        assert_ne!(compat.supports_additional_tools, Some(true), "{id}");
        assert_ne!(compat.supports_tool_search, Some(true), "{id}");
    }
    let dynamic = get_model("openai", "gpt-5.6-luna");
    let compat = dynamic.compat.as_ref().expect("dynamic compat");
    assert_eq!(compat.supports_additional_tools, Some(true));
    assert_eq!(compat.supports_tool_search, Some(true));

    for (provider, id) in [("kimi-coding", "k3.1-pro"), ("moonshotai", "kimi-k3.1-pro")] {
        let model = get_model(provider, id);
        assert!(model.reasoning);
        assert_eq!(model.max_tokens, 1_048_576);
        assert_eq!(model.cost.rates.input, 2.0);
        assert_eq!(model.cost.rates.output, 10.0);
        assert_eq!(model.cost.rates.cache_read, 0.2);
        assert_eq!(model.cost.rates.cache_write, 0.0);
        let compat = model.compat.as_ref().expect("K3.1 compat");
        assert_eq!(compat.supports_mid_convo_tool_additions, Some(true));
        assert_eq!(compat.thinking_format, Some(ThinkingFormat::Openai));
    }

    let deepseek = get_model("opencode", "deepseek-v4.1-flash");
    assert_eq!(
        deepseek
            .compat
            .as_ref()
            .and_then(|compat| compat.supports_long_cache_retention),
        Some(false)
    );
}

// ---------------------------------------------------------------------------
// T26: Baseten golden tests (port of baseten-models.test.ts @ c1019d920)
// ---------------------------------------------------------------------------

fn get_model(provider: &str, id: &str) -> rpi_ai::types::Model {
    get_builtin_models(provider)
        .iter()
        .find(|m| m.id == id)
        .unwrap_or_else(|| {
            let available: Vec<&str> = get_builtin_models(provider)
                .iter()
                .map(|model| model.id.as_str())
                .collect();
            panic!("model {provider}/{id} not found; available: {available:?}")
        })
        .clone()
}

/// "registers GLM 5.2 as the default OpenAI-compatible reasoning model"
/// (baseten-models.test.ts).
#[test]
fn test_baseten_glm52_reasoning_model_fields() {
    let model = get_model("baseten", "zai-org/GLM-5.2");
    assert_eq!(model.api.as_str(), "openai-completions");
    assert_eq!(model.provider, "baseten");
    assert_eq!(model.base_url, "https://inference.baseten.co/v1");
    assert!(model.reasoning);
    // thinkingLevelMap: off→none, high→high, max→max (rest null)
    let tlm = model.thinking_level_map.as_ref().expect("thinkingLevelMap");
    assert_eq!(
        tlm.get(&rpi_ai::types::ModelThinkingLevel::Off),
        Some(&Some("none".to_owned()))
    );
    assert_eq!(
        tlm.get(&rpi_ai::types::ModelThinkingLevel::High),
        Some(&Some("high".to_owned()))
    );
    assert_eq!(
        tlm.get(&rpi_ai::types::ModelThinkingLevel::Max),
        Some(&Some("max".to_owned()))
    );
    assert_eq!(model.input, vec![InputModality::Text]);
    assert_eq!(model.context_window, 1048576);
    assert_eq!(model.max_tokens, 131072);
    assert_eq!(model.cost.rates.input, 1.4);
    assert_eq!(model.cost.rates.output, 4.4);
    // models.dev quoted 0.14 in the 2026-10-27 snapshot (was 0.3).
    assert_eq!(model.cost.rates.cache_read, 0.14);
    assert_eq!(model.cost.rates.cache_write, 0.0);

    let compat = model.compat.as_ref().expect("compat");
    assert_eq!(compat.supports_store, Some(false));
    // v1.6.0 (#10741): the generator no longer pins `supportsDeveloperRole`
    // for non-OpenAI hosts; the adapter defaults to system by baseUrl.
    assert_eq!(compat.supports_developer_role, None);
    assert_eq!(compat.supports_reasoning_effort, Some(true));
    assert_eq!(compat.supports_usage_in_streaming, Some(true));
    assert_eq!(compat.max_tokens_field, Some(MaxTokensField::MaxTokens));
    assert_eq!(compat.supports_strict_mode, Some(true));
    assert_eq!(compat.supports_long_cache_retention, Some(false));
    assert_eq!(compat.thinking_format, Some(ThinkingFormat::Baseten));
    // chatTemplateArgs: { enable_thinking: { $var: "thinking.enabled" } }
    let cta = compat
        .chat_template_args
        .as_ref()
        .expect("chatTemplateArgs");
    assert!(cta.contains_key("enable_thinking"));
}

/// GLM 5.2 combines the chat-template thinking toggle with reasoning effort.
/// Kimi K2.6 left the public catalog in the 2026-10-27 snapshot, so the
/// toggle-format assertion now uses the current GLM fixture.
#[test]
fn test_baseten_glm52_toggle_and_effort_thinking() {
    let model = get_model("baseten", "zai-org/GLM-5.2");
    let tlm = model.thinking_level_map.as_ref().expect("thinkingLevelMap");
    assert_eq!(
        tlm.get(&rpi_ai::types::ModelThinkingLevel::Off),
        Some(&Some("none".to_owned()))
    );
    assert_eq!(
        tlm.get(&rpi_ai::types::ModelThinkingLevel::High),
        Some(&Some("high".to_owned()))
    );
    assert_eq!(
        tlm.get(&rpi_ai::types::ModelThinkingLevel::Max),
        Some(&Some("max".to_owned()))
    );

    let compat = model.compat.as_ref().expect("compat");
    assert_eq!(compat.supports_reasoning_effort, Some(true));
    assert_eq!(compat.thinking_format, Some(ThinkingFormat::Baseten));
    assert!(compat.chat_template_args.is_some());
}

/// "resolves BASETEN_API_KEY from the environment" (baseten-models.test.ts).
#[test]
fn test_baseten_env_key_resolution() {
    let env = ProviderEnv::from([("BASETEN_API_KEY".to_owned(), "test-baseten-key".to_owned())]);
    assert_eq!(
        find_env_keys("baseten", Some(&env)),
        Some(vec!["BASETEN_API_KEY".to_owned()])
    );
    assert_eq!(
        get_env_api_key("baseten", Some(&env)).as_deref(),
        Some("test-baseten-key")
    );
}

/// All Baseten models are non-deprecated (the generator's
/// `processBasetenModels` skips status=="deprecated").
#[test]
fn test_baseten_deprecated_models_filtered() {
    let models = get_builtin_models("baseten");
    // 16 models remain after deprecated filtering in the 2026-12-18
    // snapshot (deepseek-ai/DeepSeek-V4.1-Flash-1214 and its Fast variant
    // joined).
    assert_eq!(
        models.len(),
        16,
        "Baseten should have 16 non-deprecated models"
    );
    // No model name or id contains "deprecated".
    for model in models.iter() {
        assert!(
            !model.id.to_lowercase().contains("deprecat")
                && !model.name.to_lowercase().contains("deprecat"),
            "deprecated model leaked: {}",
            model.id
        );
    }
}

// ---------------------------------------------------------------------------
// T26: Qwen Token Plan Individual strict whitelist
// (port of generate-models-strict.test.ts @ c03d78bdc)
// ---------------------------------------------------------------------------

/// The upstream Individual whitelist has exactly 10 IDs in the v1.5.2
/// snapshot; the vendored catalog must match. Upstream drift = explicit failure.
/// Port of `assertExactModelIds` intent (qwen-token-plan-models.test.ts).
#[test]
fn test_qwen_token_plan_individual_whitelist_exact() {
    const EXPECTED: &[&str] = &[
        "deepseek-v4-flash-0731",
        "deepseek-v4-pro",
        "deepseek-v4-pro-0813",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-1017",
        "glm-5.2",
        "glm-5.3",
        "qwen3.6-flash",
        "qwen3.7-max",
        "qwen3.7-plus",
        "qwen3.8-flash",
        "qwen3.8-max",
        "qwen4-max",
    ];
    let models = get_builtin_models("qwen-token-plan-individual");
    let mut actual: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    actual.sort();
    let mut expected: Vec<&str> = EXPECTED.to_vec();
    expected.sort();
    assert_eq!(
        actual, expected,
        "qwen-token-plan-individual whitelist diverged"
    );
    assert_eq!(models.len(), 13);
}

/// Individual variant prefers QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY, falls back
/// to the shared QWEN_TOKEN_PLAN_API_KEY, and uses the v1.7.0 gateway.
#[test]
fn test_qwen_token_plan_individual_shares_api_key() {
    let env = ProviderEnv::from([
        (
            "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY".to_owned(),
            "plan-key".to_owned(),
        ),
        (
            "QWEN_TOKEN_PLAN_API_KEY".to_owned(),
            "shared-key".to_owned(),
        ),
    ]);
    assert_eq!(
        find_env_keys("qwen-token-plan-individual", Some(&env)),
        Some(vec![
            "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY".to_owned(),
            "QWEN_TOKEN_PLAN_API_KEY".to_owned()
        ])
    );
    let shared_only = ProviderEnv::from([(
        "QWEN_TOKEN_PLAN_API_KEY".to_owned(),
        "shared-key".to_owned(),
    )]);
    assert_eq!(
        find_env_keys("qwen-token-plan-individual", Some(&shared_only)),
        Some(vec!["QWEN_TOKEN_PLAN_API_KEY".to_owned()])
    );
    let models = get_builtin_models("qwen-token-plan-individual");
    let first = models.first().expect("has models");
    assert_eq!(
        first.base_url,
        "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1"
    );
}

/// The Individual CN variant carries the same 10-model whitelist on the China
/// endpoint and uses QWEN_TOKEN_PLAN_CN_API_KEY (qwen-token-plan-models.test.ts
/// @ b4afdddf).
#[test]
fn test_qwen_token_plan_individual_cn_catalog_and_api_key() {
    let models = get_builtin_models("qwen-token-plan-individual-cn");
    assert_eq!(models.len(), 13);
    assert!(models.iter().any(|model| model.id == "glm-5.3"));
    assert!(models.iter().any(|model| model.id == "qwen3.8-max"));
    assert!(models.iter().any(|model| model.id == "qwen4-max"));
    assert!(
        models
            .iter()
            .all(|model| model.base_url.contains("token-plan.maas.qianwenaiapi.com"))
    );
    let env = ProviderEnv::from([
        (
            "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY".to_owned(),
            "plan-key".to_owned(),
        ),
        ("QWEN_TOKEN_PLAN_CN_API_KEY".to_owned(), "cn-key".to_owned()),
    ]);
    assert_eq!(
        find_env_keys("qwen-token-plan-individual-cn", Some(&env)),
        Some(vec![
            "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY".to_owned(),
            "QWEN_TOKEN_PLAN_CN_API_KEY".to_owned()
        ])
    );
}

// ---------------------------------------------------------------------------
// T26: Catalog correction assertions (8 items, data baked into vendored JSON)
// ---------------------------------------------------------------------------

/// 1. qwen3.8-max-preview → qwen3.8-max (2f7f75a20, #7670).
#[test]
fn test_correction_qwen38_max_rename() {
    let models = get_builtin_models("qwen-token-plan-individual");
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert!(
        ids.contains(&"qwen3.8-max"),
        "qwen3.8-max should be present"
    );
    assert!(
        !ids.contains(&"qwen3.8-max-preview"),
        "qwen3.8-max-preview should be absent"
    );
}

/// 2. Copilot Grok 4.5 routed via Responses API (720f0e8ee, #7560).
#[test]
fn test_correction_copilot_grok45_responses() {
    let model = get_model("github-copilot", "grok-4.5");
    assert_eq!(model.api.as_str(), "openai-responses");
}

/// 2c. #9423 (12f59336a, FR-D R2): the retired deepseek-v4-flash / vision
/// aliases are gone, the canonical `deepseek-flash` (V4.1 Flash) is
/// published with refreshed pricing. (Catalog data was refreshed with the
/// 2026-09-14 D-101 snapshot which already includes this fix; the assertion
/// pins the shipped state.)
#[test]
fn test_correction_deepseek_flash_catalog() {
    let ids: Vec<&str> = get_builtin_models("deepseek")
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert!(ids.contains(&"deepseek-flash"), "ids: {ids:?}");
    assert!(
        !ids.contains(&"deepseek-v4-flash"),
        "retired alias present: {ids:?}"
    );
    assert!(
        !ids.contains(&"deepseek-v4-flash-vision-exp"),
        "retired alias present: {ids:?}"
    );
    let model = get_model("deepseek", "deepseek-flash");
    let cost = &model.cost.rates;
    assert_eq!(cost.input, 0.3);
    assert_eq!(cost.output, 1.2);
}

/// 2b. All Copilot GPT models route through the Responses API (#9253,
/// 7d8ab31a4 — upstream `model-catalog-types.test.ts` "routes all GitHub
/// Copilot GPT models through the Responses API"; generator rule
/// `needsResponsesApi = gpt- | grok- | oswe | mai-`, incl. GPT-6 Astra).
#[test]
fn test_correction_copilot_gpt_models_responses() {
    let gpt_models: Vec<rpi_ai::types::Model> =
        rpi_ai::generated::get_builtin_models("github-copilot")
            .iter()
            .filter(|model| model.id.starts_with("gpt-"))
            .cloned()
            .collect();
    assert!(
        !gpt_models.is_empty(),
        "catalog must contain Copilot GPT models"
    );
    for model in &gpt_models {
        assert_eq!(
            model.api.as_str(),
            "openai-responses",
            "Copilot model {} must route via Responses",
            model.id
        );
    }
    // GPT-6 Astra is the #9253 regression model (upstream #9209).
    assert_eq!(
        get_model("github-copilot", "gpt-6-astra").api.as_str(),
        "openai-responses"
    );
}

/// 3. Fireworks Kimi K3: openai-completions + reasoning-effort + deferred
///    tools (a688e257c, #7199).
#[test]
fn test_correction_fireworks_kimi_k3_compat() {
    let model = get_model("fireworks", "accounts/fireworks/models/kimi-k3");
    assert_eq!(model.api.as_str(), "openai-completions");
    let compat = model.compat.as_ref().expect("compat");
    assert_eq!(compat.thinking_format, Some(ThinkingFormat::Openai));
    assert_eq!(
        compat.requires_reasoning_content_on_assistant_messages,
        Some(true)
    );
    // Post-#9548 catalog shape: the Kimi deferred-tools face is expressed as
    // mid-conversation system/tool-addition support (9e05370b2 rework;
    // deferredToolsMode left the catalog). Wire-side convergence: V15-06
    // (T-V15-02-1).
    assert_eq!(compat.supports_mid_convo_system_messages, Some(true));
    assert_eq!(compat.supports_mid_convo_tool_additions, Some(true));
    assert_eq!(compat.supports_mid_convo_tool_changes, None);
    assert_eq!(compat.send_session_affinity_headers, Some(true));
}

/// 4. Fireworks GLM 5.3: session affinity + no long cache retention
///    (b9497c8c1, #7676; id renamed glm-5p2 → glm-5p3 in the 2026-10-01
///    snapshot).
#[test]
fn test_correction_fireworks_glm53_session_affinity() {
    let model = get_model("fireworks", "accounts/fireworks/models/glm-5p3");
    assert_eq!(model.api.as_str(), "openai-completions");
    let compat = model.compat.as_ref().expect("compat");
    assert_eq!(compat.send_session_affinity_headers, Some(true));
    assert_eq!(compat.supports_long_cache_retention, Some(false));
}

/// 5. GPT-5.6 Terra/Luna price reduction (b889a0ce3).
#[test]
fn test_correction_gpt56_pricing() {
    let luna = get_model("openai", "gpt-5.6-luna");
    assert_eq!(luna.cost.rates.input, 0.2);
    assert_eq!(luna.cost.rates.output, 1.2);
    assert_eq!(luna.cost.rates.cache_read, 0.02);
    assert_eq!(luna.cost.rates.cache_write, 0.25);

    let terra = get_model("openai", "gpt-5.6-terra");
    assert_eq!(terra.cost.rates.input, 2.0);
    assert_eq!(terra.cost.rates.output, 12.0);
    assert_eq!(terra.cost.rates.cache_read, 0.2);
    assert_eq!(terra.cost.rates.cache_write, 2.5);
}

/// 6. Groq Qwen reasoning override → qwen/qwen3.6-27b (71f6c25c3).
#[test]
fn test_correction_groq_qwen_reasoning_override() {
    // v1.7.0 (#12202): Groq skips models.dev-deprecated models, so the
    // qwen3.6-27b entry (and its former reasoning override) is gone.
    let models = get_builtin_models("groq");
    assert!(
        !models.iter().any(|m| m.id == "qwen/qwen3.6-27b"),
        "deprecated Groq qwen models must be skipped"
    );
    assert!(!models.iter().any(|m| m.id == "qwen/qwen3-32b"));
    assert!(!models.iter().any(|m| m.id == "llama-3.1-8b-instant"));
    assert!(!models.iter().any(|m| m.id == "llama-3.3-70b-versatile"));
}

/// 7. OpenCode Go display name (05558a792, #7157).
#[test]
fn test_correction_opencode_go_display_name() {
    let go_provider = rpi_ai::providers::builtin_providers()
        .into_iter()
        .find(|p| p.id() == "opencode-go")
        .expect("opencode-go provider");
    assert_eq!(go_provider.name(), "OpenCode Go");
}

/// 8. Copilot policy fallback is tested in auth/oauth/github_copilot.rs
///    (parse_available_model_ids_policy_fallback_* tests). This test
///    verifies the Individual-endpoint base URL is correct.
#[test]
fn test_correction_copilot_individual_endpoint() {
    let copilot = rpi_ai::providers::builtin_providers()
        .into_iter()
        .find(|p| p.id() == "github-copilot")
        .expect("github-copilot provider");
    assert_eq!(
        copilot.base_url(),
        Some("https://api.individual.githubcopilot.com")
    );
}

/// #10326 (`4665fafb4`): Bedrock OpenAI models keep their models.dev pricing
/// tiers, so long-context requests cost the long-context rate.
#[test]
fn test_correction_bedrock_openai_cost_tiers() {
    for id in ["global.openai.gpt-6-sol", "us.openai.gpt-5.6-luna"] {
        let model = get_model("amazon-bedrock", id);
        let tiers = model
            .cost
            .tiers
            .as_ref()
            .unwrap_or_else(|| panic!("{id} must carry pricing tiers"));
        assert!(
            tiers.iter().any(|tier| tier.input_tokens_above == 272_000),
            "{id}: {tiers:?}"
        );
        assert!(
            tiers
                .iter()
                .any(|tier| tier.rates.input > model.cost.rates.input),
            "{id}: the long-context tier must be more expensive"
        );
    }
}

/// `c10bfb0d7`: the Cloudflare AI Gateway `/anthropic` passthrough forwards
/// the model id unchanged, so the catalog uses dashed Claude ids.
#[test]
fn test_correction_cloudflare_gateway_dashed_claude_ids() {
    for id in ["claude-opus-5-5", "claude-haiku-4-5", "claude-sonnet-5-5"] {
        let model = get_model("cloudflare-ai-gateway", id);
        assert_eq!(model.id, id);
        assert_eq!(model.api.as_str(), "anthropic-messages");
    }
    // No dotted ids survive (Anthropic rejects them with a 404).
    assert!(
        get_builtin_models("cloudflare-ai-gateway")
            .iter()
            .filter(|model| model.api.as_str() == "anthropic-messages")
            .all(|model| !model.id.contains('.')),
        "dotted Claude ids must not ship"
    );
}
