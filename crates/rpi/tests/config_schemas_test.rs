//! V18-02 R3.1.1: the four published configuration schemas are generated from
//! rpi's typed configuration models, branded for revpi.dev and free of pi.dev
//! endpoints. These tests pin the public artifacts and check both published
//! validation and the runtime loader contract.

use std::path::PathBuf;

use jsonschema::Validator;
use serde_json::Value;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn assert_no_app_brand(value: &Value, path: &str) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "$comment" {
                    continue;
                }
                assert_no_app_brand(child, &format!("{path}.{key}"));
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                assert_no_app_brand(child, &format!("{path}[{index}]"));
            }
        }
        Value::String(text) => {
            for needle in ["Pi ", "pi infers", "pi-controlled"] {
                let unbranded = text.match_indices(needle).any(|(index, _)| {
                    index == 0 || !text.as_bytes()[index - 1].eq_ignore_ascii_case(&b'r')
                });
                assert!(
                    !unbranded,
                    "{path}: app-branded schema text {needle:?}: {text}"
                );
            }
        }
        _ => {}
    }
}

fn schema(name: &str) -> (Value, Validator) {
    let path = root().join("schemas").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let value: Value = serde_json::from_str(&text).expect("schema json");
    let validator = Validator::new(&value).expect("valid draft 2020-12 schema");
    (value, validator)
}

fn assert_valid_meta_schema(value: &Value) {
    assert!(jsonschema::meta::is_valid(value));
    jsonschema::meta::validate(value).expect("valid meta-schema");
    let validator = jsonschema::meta::validator_for(value).expect("built-in meta-validator");
    assert_eq!(validator.iter_errors(value).count(), 0);
}

#[test]
fn generated_schemas_pass_all_native_meta_validation_entry_points() {
    assert_valid_meta_schema(&rpi::core::config_schemas::settings_schema());
    assert_valid_meta_schema(&rpi_ai::models_json::ModelsJson::schema_document());
    for name in [
        "settings.schema.json",
        "models.schema.json",
        "keybindings.schema.json",
        "theme.schema.json",
    ] {
        assert_valid_meta_schema(&schema(name).0);
    }
    let invalid = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": 42
    });
    assert!(!jsonschema::meta::is_valid(&invalid));
    assert!(jsonschema::meta::validate(&invalid).is_err());
    let validator = jsonschema::meta::validator_for(&invalid).expect("built-in meta-validator");
    assert!(validator.iter_errors(&invalid).next().is_some());
}

#[test]
fn schemas_are_branded_and_complete() {
    for name in [
        "settings.schema.json",
        "models.schema.json",
        "keybindings.schema.json",
        "theme.schema.json",
    ] {
        let path = root().join("schemas").join(name);
        let text = std::fs::read_to_string(&path).expect("schema");
        assert!(!text.contains("https://pi.dev"), "{name}: pi.dev endpoint");
        assert!(text.contains("https://revpi.dev/schemas/"), "{name}: id");
        let value: Value = serde_json::from_str(&text).expect("json");
        assert_no_app_brand(&value, name);
        assert_eq!(
            value["$schema"], "https://json-schema.org/draft/2020-12/schema",
            "{name}: draft"
        );
        assert_eq!(
            value["$id"],
            format!("https://revpi.dev/schemas/{name}"),
            "{name}: $id"
        );
    }
}

#[test]
fn site_schema_copies_match_when_the_checkout_is_present() {
    let site = root().join("../rpi-pages/schemas");
    if !site.is_dir() {
        return;
    }
    for name in [
        "settings.schema.json",
        "models.schema.json",
        "keybindings.schema.json",
        "theme.schema.json",
    ] {
        assert_eq!(
            std::fs::read(root().join("schemas").join(name)).expect("repo schema"),
            std::fs::read(site.join(name)).expect("site schema"),
            "{name}: site copy is stale"
        );
    }
}

#[test]
fn settings_schema_accepts_rpi_own_keys_and_share_destination() {
    let (_schema, validator) = schema("settings.schema.json");
    let settings = serde_json::json!({
        "$schema": "https://revpi.dev/schemas/settings.schema.json",
        "defaultProvider": "dgx-spark",
        "sessionShareDestination": "gist",
        "statusLine": {"type": "command", "command": "python3 statusline.py"},
        "usage": {"providers": {"deepseek": {"script": "deepseek.py"}}},
        "modelCatalogUrl": "https://revpi.dev/api/models",
        "notices": {"cacheMisses": true, "reasoningDrops": false},
        "versionCheckUrl": "https://revpi.dev/api/latest-version.json"
    });
    assert!(
        validator.is_valid(&settings),
        "settings: {:?}",
        validator.iter_errors(&settings).collect::<Vec<_>>()
    );
    let bad = serde_json::json!({"sessionShareDestination": "elsewhere"});
    assert!(!validator.is_valid(&bad), "unknown destination rejected");
}

/// V110-02 FR-A (Pi v1.7.0 BREAKING, ADR-0051 decision 3): install telemetry
/// is gone — the schema no longer declares `enableInstallTelemetry` or the
/// rpi-specific `telemetryUrl`, and `notices` replaces `showCacheMissNotices`.
/// Old settings that still carry the removed keys stay loadable through the
/// unknown-key policy (the loader migrates `showCacheMissNotices` to
/// `notices.*` and drops the telemetry keys on the next save).
#[test]
fn settings_schema_drops_install_telemetry_and_keeps_legacy_keys_loadable() {
    let (schema, validator) = schema("settings.schema.json");
    let properties = schema["properties"]
        .as_object()
        .expect("settings properties");
    assert!(
        !properties.contains_key("enableInstallTelemetry"),
        "install telemetry setting removed"
    );
    assert!(
        !properties.contains_key("telemetryUrl"),
        "rpi-specific telemetry endpoint removed"
    );
    assert!(
        !properties.contains_key("showCacheMissNotices"),
        "legacy notice switch replaced by notices.*"
    );
    // `notices` is an optional object: `anyOf [NoticeSettings, null]` with
    // the typed shape under `$defs`.
    let notices = properties.get("notices").expect("notices object");
    assert_eq!(
        notices["anyOf"][0]["$ref"], "#/$defs/NoticeSettings",
        "notices references the typed NoticeSettings definition"
    );
    let notice_keys = schema["$defs"]["NoticeSettings"]["properties"]
        .as_object()
        .expect("notices properties");
    for key in [
        "cacheMisses",
        "cacheWarming",
        "compactionCosts",
        "reasoningDrops",
    ] {
        assert!(notice_keys.contains_key(key), "notices.{key} declared");
    }

    let legacy = serde_json::json!({
        "enableInstallTelemetry": false,
        "telemetryUrl": "off",
        "showCacheMissNotices": true
    });
    assert!(
        validator.is_valid(&legacy),
        "legacy keys load through the unknown-key policy: {:?}",
        validator.iter_errors(&legacy).collect::<Vec<_>>()
    );
}

#[test]
fn settings_schema_describes_rpi_share_destination_semantics() {
    let text = std::fs::read_to_string(root().join("schemas/settings.schema.json"))
        .expect("settings schema");
    let value: Value = serde_json::from_str(&text).expect("json");
    let description = value["properties"]["sessionShareDestination"]["description"]
        .as_str()
        .expect("description");
    assert_eq!(
        description,
        "Destination used by /share. \"auto\" and \"gist\" create a GitHub gist; \"radius\" is recognized but unsupported and fails explicitly."
    );
    assert!(
        !description.contains("Radius when authenticated"),
        "rpi has no Radius share backend: {description}"
    );
}

#[test]
fn builtin_theme_validates_against_the_published_theme_schema() {
    let (_schema, validator) = schema("theme.schema.json");
    let theme_path =
        root().join("external/pi/packages/coding-agent/src/modes/interactive/theme/dark.json");
    let theme: Value =
        serde_json::from_str(&std::fs::read_to_string(&theme_path).expect("upstream dark theme"))
            .expect("theme json");
    assert!(
        validator.is_valid(&theme),
        "theme: {:?}",
        validator.iter_errors(&theme).collect::<Vec<_>>()
    );
}

#[test]
fn settings_schema_rejects_invalid_rpi_own_values() {
    let (_schema, validator) = schema("settings.schema.json");
    for settings in [
        serde_json::json!({"usage": {"providers": {"deepseek": {"script": 42}}}}),
        serde_json::json!({"usage": {"providers": {"deepseek": ""}}}),
        serde_json::json!({"usage": {"timeoutMs": -1}}),
        serde_json::json!({"statusLine": {"type": "other"}}),
        serde_json::json!({"terminal": {"images": "other"}}),
    ] {
        assert!(!validator.is_valid(&settings), "accepted {settings}");
    }
}

#[test]
fn settings_schema_and_loader_share_numeric_union_and_null_contracts() {
    let (_schema, validator) = schema("settings.schema.json");
    let check = |settings: Value, accepted: bool| {
        assert_eq!(
            validator.is_valid(&settings),
            accepted,
            "schema {settings}: {:?}",
            validator.iter_errors(&settings).collect::<Vec<_>>()
        );
        assert_eq!(
            rpi::core::config_schemas::validate_settings_document(&settings).is_ok(),
            accepted,
            "typed loader {settings}"
        );
    };
    check(
        serde_json::json!({
            "usage": {"timeoutMs": 1500.9},
            "codemode": {"inlineBudget": 12.9},
            "branchSummary": {"reserveTokens": 10.9},
            "retry": {"maxRetries": 3.9, "provider": {"timeoutMs": 10.9}},
            "terminal": {"imageWidthCells": 80.9},
            "fullscreenWheelScrollLines": 7.9,
            "editorPaddingX": 2.9,
            "autocompleteMaxVisible": 9.9
        }),
        true,
    );
    for settings in [
        serde_json::json!({"compaction": {"reserveTokens": 12.9}}),
        serde_json::json!({"thinkingBudgets": {"medium": 100.9}}),
        serde_json::json!({"usage": {"refreshMs": 200.9}}),
        serde_json::json!({"statusLine": {"type": "command"}}),
        serde_json::json!({"statusLine": {"type": "command", "command": "  "}}),
        serde_json::json!({"statusLine": {"command": "status"}}),
        serde_json::json!({"usage": {"providers": {"": "deepseek.py"}}}),
        serde_json::json!({"defaultModel": null}),
        serde_json::json!({"retry": {"provider": {"timeoutMs": null}}}),
    ] {
        check(settings, false);
    }
}

#[test]
fn runtime_settings_preserve_null_merging_but_validate_rpi_scopes() {
    let (_schema, validator) = schema("settings.schema.json");
    for settings in [
        serde_json::json!({"theme": null}),
        serde_json::json!({"queueMode": null}),
        serde_json::json!({"packages": null}),
        serde_json::json!({"retry": {"provider": {"timeoutMs": null}}}),
    ] {
        assert!(!validator.is_valid(&settings));
        rpi::core::config_schemas::validate_runtime_settings_document(&settings)
            .expect("raw merge value stays loadable");
    }
    for settings in [
        serde_json::json!({"usage": null}),
        serde_json::json!({"statusLine": null}),
    ] {
        assert!(rpi::core::config_schemas::validate_runtime_settings_document(&settings).is_err());
    }
}

#[test]
fn models_and_keybindings_schemas_enforce_their_typed_shapes() {
    let (_models, models) = schema("models.schema.json");
    let mut valid = serde_json::json!({"providers": {}});
    valid["providers"]["custom"] = serde_json::json!({
        "baseUrl": "https://example.test/v1",
        "oauth": "radius",
        "models": [{"id": "m1", "thinkingLevelMap": {"high": null}}],
        "modelOverrides": {"m1": {"thinkingLevelMap": {"low": null}}}
    });
    let mut invalid = serde_json::json!({"providers": {}});
    invalid["providers"]["custom"] = serde_json::json!({
        "baseUrl": "https://example.test/v1",
        "oauth": "other",
        "models": [{"id": "m1"}]
    });
    assert!(models.is_valid(&valid));
    assert!(!models.is_valid(&invalid));
    valid["providers"]["custom"]["compat"] = serde_json::json!({
        "supportsStore": true,
        "chatTemplateKwargs": {"plain": null},
        "openRouterRouting": {"sort": {"partition": null}}
    });
    assert!(models.is_valid(&valid));
    for provider in [
        serde_json::json!({"baseUrl": ""}),
        serde_json::json!({"baseUrl": null}),
        serde_json::json!({"models": [{"id": ""}]}),
        serde_json::json!({"models": [{"id": "m", "contextWindow": 0}]}),
        serde_json::json!({"modelOverrides": {"m": {"maxTokens": 0}}}),
        serde_json::json!({"models": [{"id": "m", "promptCache": {"short": 0}}]}),
        serde_json::json!({"models": [{"id": "m", "inputLimits": {"maxRequestBytes": 0}}]}),
        serde_json::json!({"models": [{"id": "m", "inputLimits": {"images": {"maxPerMessage": 0}}}]}),
        serde_json::json!({"compat": {"supportsStore": "yes"}}),
    ] {
        let candidate = serde_json::json!({"providers": {"custom": provider}});
        assert!(!models.is_valid(&candidate), "accepted {candidate}");
    }

    let (_keybindings, keybindings) = schema("keybindings.schema.json");
    assert!(keybindings.is_valid(&serde_json::json!({"tui.editor.cursorUp": ["ctrl+up", "up"]})));
    assert!(!keybindings.is_valid(&serde_json::json!({"tui.editor.cursorUp": 42})));
}

#[test]
fn models_schema_includes_anthropic_message_threads_compat() {
    for value in [
        rpi::core::config_schemas::models_schema(),
        schema("models.schema.json").0,
    ] {
        let field = &value["$defs"]["ModelCompat"]["properties"]["supportsMessageThreads"];
        assert!(field.is_object(), "missing supportsMessageThreads");
        assert_eq!(field["type"], serde_json::json!(["boolean"]));
    }
}

#[test]
fn extension_changelog_versions_are_string_records() {
    let (_schema, validator) = schema("settings.schema.json");
    assert!(validator.is_valid(&serde_json::json!({
        "extensionChangelogVersions": {"[\"npm:demo\",\"user\"]": "1.2.0"}
    })));
    assert!(!validator.is_valid(&serde_json::json!({
        "extensionChangelogVersions": {"npm:demo": 42}
    })));
}

#[test]
fn self_update_command_wrapper_is_not_a_supported_setting() {
    let (settings, _validator) = schema("settings.schema.json");
    assert!(settings["properties"].get("selfUpdateCommand").is_none());
    assert!(
        settings["properties"]
            .get("extensionChangelogVersions")
            .is_some()
    );
}
