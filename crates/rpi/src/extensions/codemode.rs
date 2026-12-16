//! The built-in `codemode` extension (port of
//! `packages/coding-agent/src/extensions/codemode/index.ts` @ Pi v1.10.0,
//! 23b38e60).
//!
//! Registered inactive (`exposure: model-only`, `defaultActive: false`);
//! activation is the `defaultTools`/`--tools` governance surface (V16-13).
//! While active, every prompt lists the tools and namespaces scripts can call
//! in the `codemode` section, as they are when the prompt starts; pending
//! namespaces (`pi.registerPendingNamespace()`) as connecting.

pub mod description;
pub mod execute;
pub mod tool;
pub mod workers;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use rpi_ext_host::loader::InlineExtension;
use rpi_ext_host::types::ToolExposure;
use serde_json::{Value, json};

use crate::extensions::codemode::description::create_codemode_section;
use crate::extensions::codemode::execute::CodemodeToolOptions;
use crate::extensions::codemode::tool::{
    CODEMODE_TOOL_NAME, DEFAULT_CODEMODE_INLINE_BUDGET, parse_tool_infos,
};

pub use tool::{CodemodeMode, CodemodeSettings, CodemodeSettingsFn};

fn error_message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// The built-in hidden `codemode` extension. `replaceable`/`builtin` naming
/// and the `-builtin:` disable surface are V16-13's governance scope.
pub fn inline_extension(
    settings: CodemodeSettingsFn,
    model_runtime: Arc<crate::core::model_runtime::ModelRuntime>,
) -> InlineExtension {
    InlineExtension::Named {
        name: "codemode".to_owned(),
        hidden: true,
        // `extensions/index.ts:11-12`: replaceable builtin (a third-party
        // extension registering the tool takes over; V16-13 FR-F R4).
        replaceable: true,
        builtin: true,
        factory: Arc::new(move |api| {
            let settings = settings.clone();
            let model_runtime = model_runtime.clone();
            Box::pin(async move {
                // The direct tools active when the last `codemode` section was
                // written; `None` before the first (index.ts:43).
                let listed: Arc<Mutex<Option<HashSet<String>>>> = Arc::new(Mutex::new(None));
                let options = CodemodeToolOptions {
                    api: api.clone(),
                    model_runtime,
                    models: true,
                    get_mode: Arc::new({
                        let settings = settings.clone();
                        move || settings().mode
                    }),
                    get_inline_budget: Arc::new({
                        let settings = settings.clone();
                        move || settings().inline_budget
                    }),
                    get_pending_namespaces: Arc::new({
                        let api = api.clone();
                        move || api.get_pending_namespaces().unwrap_or_default()
                    }),
                    get_tool_namespace: Arc::new({
                        let api = api.clone();
                        move |name| {
                            parse_tool_infos(&api)
                                .into_iter()
                                .find(|tool| tool.name == name)
                                .and_then(|tool| tool.namespace)
                        }
                    }),
                    get_tool_guidelines: Arc::new({
                        let api = api.clone();
                        move || {
                            parse_tool_infos(&api)
                                .into_iter()
                                .map(|tool| (tool.name, tool.prompt_guidelines))
                                .collect::<HashMap<String, Vec<String>>>()
                        }
                    }),
                    get_listed_tools: Arc::new({
                        let listed = listed.clone();
                        move || {
                            listed
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .clone()
                        }
                    }),
                };
                api.register_tool(tool::create_codemode_tool_definition(options))
                    .map_err(error_message)?;
                {
                    let handler_api = api.clone();
                    let settings = settings.clone();
                    let listed = listed.clone();
                    api.on(
                        "before_agent_start",
                        Arc::new(move |event, _ctx| {
                            let api = handler_api.clone();
                            let settings = settings.clone();
                            let listed = listed.clone();
                            Box::pin(async move {
                                let _ = event;
                                let active: HashSet<String> = api
                                    .get_active_tools()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .collect();
                                let tools = parse_tool_infos(&api);
                                let listed_now: HashSet<String> = tools
                                    .iter()
                                    .filter(|tool| {
                                        tool.exposure == ToolExposure::Direct
                                            && active.contains(&tool.name)
                                    })
                                    .map(|tool| tool.name.clone())
                                    .collect();
                                *listed.lock().unwrap_or_else(|error| error.into_inner()) =
                                    Some(listed_now);
                                let settings = settings();
                                let budget = settings
                                    .inline_budget
                                    .map(|budget| budget as usize)
                                    .unwrap_or(DEFAULT_CODEMODE_INLINE_BUDGET);
                                let section = if active.contains(CODEMODE_TOOL_NAME) {
                                    let pending = api.get_pending_namespaces().unwrap_or_default();
                                    create_codemode_section(
                                        &tools,
                                        &pending,
                                        &active,
                                        settings.mode,
                                        budget,
                                    )
                                } else {
                                    None
                                };
                                Ok(json!({
                                    "systemPromptOptions": {
                                        "sections": {
                                            CODEMODE_TOOL_NAME: section
                                                .map(Value::String)
                                                .unwrap_or(Value::Null),
                                        },
                                    },
                                }))
                            })
                        }),
                    )
                    .map_err(error_message)?;
                }
                Ok(())
            })
        }),
    }
}
