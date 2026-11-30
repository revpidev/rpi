//! Cwd-bound runtime services for one effective session cwd.
//!
//! Port of `packages/coding-agent/src/core/agent-session-services.ts` @ pi
//! 0.82.1 (2efa728).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::cli::args::UnknownFlagValue;
use crate::cli::diagnostics::DiagnosticLevel;
use crate::config::get_agent_dir;
use crate::core::model_runtime::{CreateModelRuntimeOptions, ModelRuntime, ModelsPathInput};
use crate::core::resource_loader::{DefaultResourceLoader, DefaultResourceLoaderOptions};
use crate::core::settings_manager::SettingsManager;
use crate::error::RpiError;
use crate::tools::path_utils::resolve_path;

/// `AgentSessionRuntimeDiagnostic` (agent-session-services.ts:25-28).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionRuntimeDiagnostic {
    /// `"info" | "warning" | "error"`.
    pub level: DiagnosticLevel,
    pub message: String,
}

/// Customizer hook for loader options (CLI resource flags).
pub type ResourceLoaderOptionsCustomizer =
    Box<dyn FnOnce(&mut DefaultResourceLoaderOptions) + Send>;

/// `AgentSessionServices` (agent-session-services.ts:72-79). The settings
/// manager is owned by the resource loader (T09 ownership model); access it
/// through the loader's `settings_manager()`/`settings_manager_mut()`.
#[derive(Clone)]
pub struct AgentSessionServices {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub model_runtime: Arc<ModelRuntime>,
    pub resource_loader: Arc<Mutex<DefaultResourceLoader>>,
    pub diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
}

/// `CreateAgentSessionServicesOptions` (agent-session-services.ts:37-45).
pub struct CreateAgentSessionServicesOptions {
    pub cwd: PathBuf,
    pub agent_dir: Option<PathBuf>,
    pub settings_manager: Option<SettingsManager>,
    pub model_runtime: Option<Arc<ModelRuntime>>,
    pub extension_flag_values: Vec<(String, UnknownFlagValue)>,
    /// Extra loader options (CLI resource flags). `cwd` / `agent_dir` /
    /// `settings_manager` are always overridden by the service inputs, like
    /// upstream (agent-session-services.ts:146-151).
    pub resource_loader_options: Option<ResourceLoaderOptionsCustomizer>,
}

/// `applyExtensionFlagValues` (agent-session-services.ts:81-127) — called by
/// the caller AFTER the extension host's final load, so only the loaded
/// extensions' registered flags decide "unknown". Boolean flags set `true`
/// regardless of the given value; string flags require a value.
pub fn apply_extension_flag_values(
    host: &rpi_ext_host::host::NativeExtensionHost,
    extension_flag_values: &[(String, UnknownFlagValue)],
) -> Vec<AgentSessionRuntimeDiagnostic> {
    let mut diagnostics = Vec::new();
    if extension_flag_values.is_empty() {
        return diagnostics;
    }
    let registered_flags = host.get_flags();
    let mut unknown: Vec<&String> = Vec::new();
    for (name, value) in extension_flag_values {
        match registered_flags.get(name) {
            None => unknown.push(name),
            Some(flag) => match (flag.flag_type, value) {
                (rpi_ext_host::types::FlagType::Boolean, _) => {
                    host.runtime()
                        .set_flag_value(name, rpi_ext_host::types::FlagValue::Boolean(true));
                }
                (rpi_ext_host::types::FlagType::String, UnknownFlagValue::String(value)) => {
                    host.runtime().set_flag_value(
                        name,
                        rpi_ext_host::types::FlagValue::String(value.clone()),
                    );
                }
                (rpi_ext_host::types::FlagType::String, UnknownFlagValue::Boolean(_)) => {
                    diagnostics.push(AgentSessionRuntimeDiagnostic {
                        level: DiagnosticLevel::Error,
                        message: format!("Extension flag \"--{name}\" requires a value"),
                    });
                }
            },
        }
    }
    if !unknown.is_empty() {
        let message = if unknown.len() == 1 {
            format!("Unknown option: --{}", unknown[0])
        } else {
            format!(
                "Unknown options: {}",
                unknown
                    .iter()
                    .map(|name| format!("--{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        diagnostics.push(AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Error,
            message,
        });
    }
    diagnostics
}

/// `createAgentSessionServices` (agent-session-services.ts:134-191).
///
/// T15 W3: `extension_flag_values` are validated and applied by the caller
/// AFTER the extension host's final load (`applyExtensionFlagValues`,
/// agent-session-services.ts:81-127, wired in app.rs): only the loaded
/// extensions' registered flags decide "unknown", so services creation no
/// longer reports them.
pub async fn create_agent_session_services(
    options: CreateAgentSessionServicesOptions,
) -> Result<AgentSessionServices, RpiError> {
    let cwd = resolve_path(
        &options.cwd.to_string_lossy(),
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    );
    let agent_dir = options
        .agent_dir
        .map(|dir| {
            resolve_path(
                &dir.to_string_lossy(),
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            )
        })
        .unwrap_or_else(get_agent_dir);

    let model_runtime = match options.model_runtime {
        Some(runtime) => runtime,
        None => {
            // `modelCatalogUrl` setting (rpi-specific, ADR-0002 §8): the
            // service layer is where settings are in scope; the runtime
            // resolves env > settings > default `https://revpi.dev` (a literal
            // `off` disables the remote catalog overlay).
            let catalog_base_url = options
                .settings_manager
                .as_ref()
                .and_then(|manager| manager.get_model_catalog_url());
            // `getClientIdentity()` (client-identity.ts @ fb0fe823): the CLI
            // agent attribution is unconditional now that install telemetry
            // is gone (V110-02 FR-A).
            let identity = options.settings_manager.as_ref().map(|_| {
                rpi_ai::utils::identity::ClientIdentity::new(crate::config::VERSION, true)
            });
            ModelRuntime::create(CreateModelRuntimeOptions {
                catalog_base_url,
                identity,
                credentials: None,
                auth_path: Some(agent_dir.join("auth.json")),
                models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
                ..Default::default()
            })
            .await
        }
    };

    let mut loader_options = DefaultResourceLoaderOptions::new(cwd.clone(), agent_dir.clone());
    loader_options.settings_manager = options.settings_manager;
    if let Some(customize) = options.resource_loader_options {
        customize(&mut loader_options);
    }
    // Service inputs always win (agent-session-services.ts:146-151).
    loader_options.cwd = cwd.clone();
    loader_options.agent_dir = agent_dir.clone();
    let mut loader = DefaultResourceLoader::new(loader_options);
    loader.reload();

    let mut diagnostics = Vec::new();
    // R2.2.2 (V17-01, rpi-own [VARIANT]): legacy Azure provider keys in
    // auth.json are reported at startup. Warning level — the diagnostic must
    // not abort startup (no rewrite, no alias; the user decides).
    for message in model_runtime.legacy_auth_key_diagnostics() {
        diagnostics.push(AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Warning,
            message: message.clone(),
        });
    }
    // Built-in (hidden) extension provider registrations drain into the
    // model runtime (agent-session-services.ts:166-178
    // `pendingNativeProviderRegistrations`): the llama.cpp extension is the
    // only built-in (extensions/index.ts `builtInExtensions`); until the T15
    // extension host lands, this is the registration seam (D-047).
    if let Err(message) = model_runtime
        .register_native_provider(crate::extensions::llama::shared_llama_provider().provider())
        .await
    {
        diagnostics.push(AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Error,
            // V16-13 FR-A R4: built-in diagnostics use the `builtin:`
            // naming.
            message: format!("Extension \"builtin:llama.cpp\" error: {message}"),
        });
    }
    // Offline refresh (agent-session-services.ts:180
    // `refresh({ allowNetwork: false })`): session startup must not block on
    // dynamic catalog network fetches.
    model_runtime
        .refresh(Some(rpi_ai::models::ModelsRefreshOptions {
            allow_network: Some(false),
            force: None,
            signal: None,
            ..Default::default()
        }))
        .await;
    // `options.extension_flag_values`: applied post-load by the caller
    // (see header); intentionally not judged here.
    let _ = &options.extension_flag_values;
    // A warning, like invalid settings (agent-session-services.ts:197-200 @
    // fb0fe823, #12522): the runtime keeps working without the file's
    // models, and an error would make the CLI exit. Every mode reports it
    // (`create_agent_session_runtime` → `take_unreported_diagnostics`), so
    // a typo such as `"contextWindow": "32000"` no longer surfaces only as
    // `Model "..." not found` or `No API key found`.
    if let Some(models_json_error) = model_runtime.get_error() {
        diagnostics.push(AgentSessionRuntimeDiagnostic {
            level: DiagnosticLevel::Warning,
            message: format!("models.json error: {models_json_error}"),
        });
    }

    Ok(AgentSessionServices {
        cwd,
        agent_dir,
        model_runtime,
        resource_loader: Arc::new(Mutex::new(loader)),
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V110-02 FR-C R1 (agent-session-services.ts:197-200 @ fb0fe823,
    /// #12522): an invalid `models.json` is reported as a warning
    /// diagnostic — every mode and SDK runtime surfaces it, so a typo such
    /// as `"contextWindow": "32000"` no longer shows up only as
    /// `Model "..." not found` or `No API key found`.
    #[tokio::test]
    async fn invalid_models_json_is_reported_as_a_warning_diagnostic() {
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let agent_dir = tmp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_INVALID_KEY",
                "models": [{"id": "m1", "contextWindow": "32000"}]
            }}}"#,
        )
        .expect("write models.json");
        let services = create_agent_session_services(CreateAgentSessionServicesOptions {
            cwd: tmp.path().join("cwd"),
            agent_dir: Some(agent_dir.clone()),
            settings_manager: None,
            model_runtime: None,
            extension_flag_values: Vec::new(),
            resource_loader_options: None,
        })
        .await
        .expect("services still come up without the file's models");
        let warning = services
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.message.starts_with("models.json error: "))
            .expect("models.json error diagnostic");
        assert_eq!(warning.level, DiagnosticLevel::Warning);
        assert!(
            warning.message.contains("Invalid models.json schema"),
            "{}",
            warning.message
        );

        // A valid file produces no such diagnostic.
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_INVALID_KEY",
                "models": [{"id": "m1", "contextWindow": 200000}]
            }}}"#,
        )
        .expect("rewrite models.json");
        let services = create_agent_session_services(CreateAgentSessionServicesOptions {
            cwd: tmp.path().join("cwd"),
            agent_dir: Some(agent_dir),
            settings_manager: None,
            model_runtime: None,
            extension_flag_values: Vec::new(),
            resource_loader_options: None,
        })
        .await
        .expect("services");
        assert!(
            !services
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.starts_with("models.json error")),
            "{:?}",
            services.diagnostics
        );
    }
}
