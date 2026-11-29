//! `core/` — mirrors `packages/coding-agent/src/core/` (design §12 mapping).

pub mod agent_session;
pub mod agent_session_runtime;
pub mod agent_session_services;
pub mod auth_guidance;
pub mod cache_stats;
pub mod cache_warming;
pub mod changelog;
pub mod compaction_runner;
pub mod config_schemas;
pub mod crash_attribution;
pub mod deprecated_extensions;
pub mod download;
pub mod early_init;
pub mod environment;
pub mod export_html;
pub mod extension_actions;
pub mod extension_context;
pub mod extension_host_adapter;
pub mod extension_registry;
pub mod extensions;
pub mod git_paths;
pub mod git_url;
pub mod highlight;
pub mod http_dispatcher;
pub mod keybindings;
pub mod model_resolver;
pub mod model_runtime;
pub mod output_guard;
pub mod package_manager;
pub mod permission_mode;
pub mod preferred_providers;
/// V19-07 counts-only probe cost harness (lib tests only: it installs the
/// counting global allocator of the lib test binary).
#[cfg(test)]
mod probe_bench;
pub mod prompt_templates;
pub mod radius;
pub mod remote_catalog_provider;
pub mod resource_loader;
pub mod self_update;
pub mod session_cwd;
pub mod session_manager;
pub mod settings_manager;
pub mod settings_write;
pub mod share;
pub mod skills;
pub mod slash_commands;
pub mod system_prompt;
pub mod themes;
pub mod tool_names;
pub mod tool_paths;
pub mod trust_manager;
pub mod usage_providers;
pub mod usage_totals;
pub mod version_check;
pub mod virtual_models;
pub mod windows_update;
