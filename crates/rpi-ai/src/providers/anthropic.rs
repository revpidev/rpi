//! Port of `packages/ai/src/providers/anthropic.ts` @ pi 0.82.1 (2efa728) —
//! the `anthropicProvider()` wiring. The non-standard api-key auth half was
//! ported earlier as [`crate::auth::anthropic_api_key_auth`]; the OAuth half
//! is [`crate::auth::anthropic_oauth`] (upstream wraps it in `lazyOAuth`,
//! which rpi deliberately does not port — see `auth/helpers.rs`).

use std::sync::Arc;

use crate::api::anthropic_messages::{AnthropicMessagesSettings, anthropic_messages_api};
use crate::auth::{ProviderAuth, anthropic_api_key_auth, anthropic_oauth};
use crate::models::{CreateProviderOptions, Provider, ProviderApi, create_provider};

/// `anthropicProvider()`.
pub fn anthropic_provider() -> Arc<dyn Provider> {
    anthropic_provider_with_settings(AnthropicMessagesSettings::default())
}

/// `anthropicProvider(settings)` (#13015): the Anthropic provider with
/// settings applied to every request (e.g. `claude_code_tool_names: false`).
pub fn anthropic_provider_with_settings(settings: AnthropicMessagesSettings) -> Arc<dyn Provider> {
    create_provider(CreateProviderOptions {
        id: "anthropic".to_owned(),
        name: Some("Anthropic".to_owned()),
        base_url: Some("https://api.anthropic.com".to_owned()),
        headers: None,
        auth: ProviderAuth {
            api_key: Some(Arc::new(anthropic_api_key_auth())),
            oauth: Some(anthropic_oauth()),
        },
        shared_all_models: Some(crate::generated::get_builtin_all_models_shared("anthropic")),
        api: ProviderApi::Single(anthropic_messages_api(settings)),
        ..Default::default()
    })
}
