//! Port of `packages/ai/src/providers/google-ai-ultra.ts` @ pi v1.10.0
//! (23b38e60, #12614).
//!
//! Google AI Ultra plan provider, signing in with the app's own Google client.
//! Not part of `builtin_providers()`: Google approves each app's client
//! separately, so an app must register its own and add this provider itself.

use std::sync::Arc;

use crate::api::google_interactions::GoogleInteractions;
use crate::auth::ProviderAuth;
pub use crate::auth::oauth::google_ai_ultra::GoogleAiUltraClient;
use crate::auth::oauth::google_ai_ultra::create_google_ai_ultra_oauth;
use crate::models::{CreateProviderOptions, Provider, ProviderApi, create_provider};

/// `googleAiUltraProvider(client)`.
pub fn google_ai_ultra_provider(client: GoogleAiUltraClient) -> Arc<dyn Provider> {
    create_provider(CreateProviderOptions {
        id: "google-ai-ultra".to_owned(),
        name: Some("Google AI Ultra plan".to_owned()),
        base_url: Some("https://generativelanguage.googleapis.com/v1beta".to_owned()),
        headers: None,
        auth: ProviderAuth {
            api_key: None,
            oauth: Some(create_google_ai_ultra_oauth(client)),
        },
        shared_all_models: Some(crate::generated::get_builtin_all_models_shared(
            "google-ai-ultra",
        )),
        api: ProviderApi::Single(Arc::new(GoogleInteractions)),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_shape_auth_and_catalog_match_upstream() {
        let provider = google_ai_ultra_provider(GoogleAiUltraClient::new("app", "secret"));
        assert_eq!(provider.id(), "google-ai-ultra");
        assert_eq!(provider.name(), "Google AI Ultra plan");
        assert_eq!(
            provider.base_url(),
            Some("https://generativelanguage.googleapis.com/v1beta")
        );
        assert!(provider.auth().api_key.is_none());
        let oauth = provider.auth().oauth.as_ref().expect("oauth auth");
        assert_eq!(oauth.name(), "Google AI Ultra plan");
        assert!(oauth.is_subscription());
        assert_eq!(oauth.login_label(), Some("Sign in with Google (AI Ultra)"));
        assert_eq!(
            oauth.signed_in_label(),
            Some("Google AI Ultra plan connected")
        );
        let models = provider.get_models();
        assert_eq!(models.len(), 4);
        assert!(
            models
                .iter()
                .all(|model| model.api.as_str() == "google-interactions")
        );
        assert!(
            crate::providers::builtin_providers()
                .iter()
                .all(|provider| provider.id() != "google-ai-ultra"),
            "google-ai-ultra must not join builtin_providers()"
        );
    }
}
