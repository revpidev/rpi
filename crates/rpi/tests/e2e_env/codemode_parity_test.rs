//! Byte-parity tests for the model-visible codemode description, prompt
//! section and discovery answers (R2-K02/K03 hard-parity surface). The
//! expected strings are generated from the pinned upstream (`external/pi` @
//! Pi v1.10.0, 23b38e60) — see `tests/fixtures/README.md`.

use std::collections::HashSet;

use rpi::extensions::codemode::description::{describe_script_call, describe_scripts};
use rpi::extensions::codemode::tool::ToolInfo;
use rpi_codemode::discovery::{
    DiscoveryCatalog, DiscoveryTool, codemode_section, discover, offered_tools_line, search_catalog,
};
use rpi_ext_host::types::ToolExposure;
use serde_json::Value;

fn tool_info(value: &Value) -> ToolInfo {
    ToolInfo {
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        description: value
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        parameters: value.get("parameters").cloned().unwrap_or(Value::Null),
        output_schema: value
            .get("outputSchema")
            .filter(|value| !value.is_null())
            .cloned(),
        exposure: ToolExposure::Direct,
        namespace: None,
        prompt_guidelines: Vec::new(),
    }
}

struct PackageDirGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: Option<String>,
}

impl PackageDirGuard {
    fn set(value: &str) -> Self {
        let lock = rpi_test_env::lock_env();
        let prev = std::env::var("RPI_PACKAGE_DIR").ok();
        rpi_test_env::set_var("RPI_PACKAGE_DIR", value);
        Self { _lock: lock, prev }
    }
}

impl Drop for PackageDirGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => rpi_test_env::set_var("RPI_PACKAGE_DIR", v),
            None => rpi_test_env::remove_var("RPI_PACKAGE_DIR"),
        }
    }
}

fn catalog_from(value: &Value) -> DiscoveryCatalog {
    serde_json::from_value(value.clone()).expect("catalog parses")
}

#[test]
fn codemode_description_and_script_call_text_match_upstream_byte_for_byte() {
    // Both sides render `<packageDir>/docs/codemode.md`; the fixture was
    // generated with this directory.
    let _pkg_dir = PackageDirGuard::set("/tmp/rpi-codemode-docs");
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/codemode-description.json"))
            .expect("fixture parses");

    for case in fixture["describeScripts"]
        .as_array()
        .expect("describeScripts")
    {
        let models = case["models"].as_bool().expect("models");
        assert_eq!(
            describe_scripts(models),
            case["text"].as_str().expect("text"),
            "describeScripts models={models}"
        );
    }

    for case in fixture["describeScriptCalls"]
        .as_array()
        .expect("describeScriptCalls")
    {
        let tool = tool_info(&case["tool"]);
        let expected = case["text"].as_str().map(str::to_owned);
        assert_eq!(
            describe_script_call(&tool),
            expected,
            "describeScriptCall {}",
            tool.name
        );
    }

    for case in fixture["describeToolOutputs"]
        .as_array()
        .expect("describeToolOutputs")
    {
        let name = case["name"].as_str().expect("name");
        let schema = case.get("outputSchema").filter(|value| !value.is_null());
        let expected = case["text"].as_str().map(str::to_owned);
        assert_eq!(
            rpi_codemode::describe_tool_output(name, schema),
            expected,
            "describeToolOutput {name}"
        );
    }
}

#[test]
fn discovery_answers_and_sections_match_upstream_byte_for_byte() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/codemode-description.json"))
            .expect("fixture parses");

    for case in fixture["apiCases"].as_array().expect("apiCases") {
        let catalog = catalog_from(&case["catalog"]);
        let args: Vec<Value> = serde_json::from_value(case["args"].clone()).expect("api args");
        let actual = discover(&catalog, "api", &args).expect("api answer");
        assert_eq!(
            actual.as_str().expect("api returns a string"),
            case["text"].as_str().expect("text"),
            "api args {}",
            case["args"]
        );
    }

    for case in fixture["sectionCases"].as_array().expect("sectionCases") {
        let catalog = catalog_from(&case["catalog"]);
        let budget = case["budget"].as_i64().expect("budget");
        let inline: HashSet<String> = case["inline"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let expected = case["text"].as_str().map(str::to_owned);
        assert_eq!(
            codemode_section(&catalog, budget, &inline),
            expected,
            "codemodeSection budget={budget}"
        );
    }

    for case in fixture["offeredCases"].as_array().expect("offeredCases") {
        let tools: Vec<DiscoveryTool> =
            serde_json::from_value(case["tools"].clone()).expect("offered tools");
        let expected = case["text"].as_str().map(str::to_owned);
        assert_eq!(offered_tools_line(&tools), expected, "offeredToolsLine");
    }

    for case in fixture["searchCases"].as_array().expect("searchCases") {
        let catalog = catalog_from(&case["catalog"]);
        let query = case["query"].as_str().expect("query");
        let limit = case["limit"].as_u64().expect("limit") as usize;
        let within: Option<Vec<String>> = case["within"].as_array().map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
        let within_namespaces: Option<Vec<_>> = within.as_ref().map(|names| {
            catalog
                .namespaces
                .iter()
                .filter(|namespace| names.contains(&namespace.name))
                .cloned()
                .collect()
        });
        let actual: Vec<String> =
            search_catalog(&catalog, query, limit, within_namespaces.as_deref())
                .into_iter()
                .map(|tool| tool.name.clone())
                .collect();
        let expected: Vec<String> = case["names"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(actual, expected, "searchCatalog {query} within={within:?}");
    }
}
