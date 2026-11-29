//! Port of `packages/ai/src/providers/github-copilot.ts` @ pi 0.82.1
//! (2efa728) — GitHub Copilot: mixed 3-API dispatch on `model.api`
//! (`anthropic-messages` / `openai-completions` / `openai-responses`) plus
//! the credential-aware `filterModels` policy.
//!
//! W5 scope notes:
//! - OAuth (`loadGitHubCopilotOAuth`: device code, enterprise domains,
//!   per-account baseUrl, policy-enable) landed in T13 W5 as
//!   [`crate::auth::oauth::github_copilot`]; the login/refresh flows write
//!   `availableModelIds` onto the credential extras, which
//!   [`GithubCopilotProvider::filter_models`] consumes.
//! - `filterModels` hangs off the [`Provider`] trait (models.ts:111); its
//!   consumer is the model runtime's availability refresh
//!   (`crates/rpi/src/core/model_runtime.rs` `refresh_availability_inner`).
//!   The provider is a thin decorator over [`create_provider`] so the filter
//!   rides along without widening `CreateProviderOptions` mid-wave.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use crate::api::anthropic_messages::AnthropicMessages;
use crate::api::openai_completions::OpenAiCompletions;
use crate::api::openai_decisions::openai_decisions_api;
use crate::api::openai_responses::OpenAiResponses;
use crate::api::typesafe_system_one::typesafe_system_one_api;
use crate::auth::oauth::github_copilot_oauth;
use crate::auth::{Credential, ProviderAuth, env_api_key_auth};
use crate::models::{
    CreateProviderOptions, Provider, ProviderApi, ProviderStreams, create_provider,
};
use crate::types::{
    ApiKind, ClassifierContext, ClassifierModel, ClassifierOptions, ClassifierResult, Model,
    ProviderClassifier, ProviderHeaders, SimpleStreamOptions, StreamOptions, TranscriptContext,
};
use crate::utils::event_stream::AssistantMessageEventStream;

/// `githubCopilotProvider()`.
pub fn github_copilot_provider() -> Arc<dyn Provider> {
    Arc::new(GithubCopilotProvider {
        inner: create_provider(CreateProviderOptions {
            id: "github-copilot".to_owned(),
            name: Some("GitHub Copilot".to_owned()),
            base_url: Some("https://api.individual.githubcopilot.com".to_owned()),
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth(
                    "GitHub Copilot token",
                    &["COPILOT_GITHUB_TOKEN"],
                ))),
                oauth: Some(github_copilot_oauth()),
            },
            shared_all_models: Some(crate::generated::get_builtin_all_models_shared(
                "github-copilot",
            )),
            classifiers: HashMap::from([
                (
                    "openai-decisions".to_owned(),
                    Arc::new(CopilotV1 {
                        inner: openai_decisions_api(),
                    }) as Arc<dyn ProviderClassifier>,
                ),
                (
                    "typesafe-system-one".to_owned(),
                    Arc::new(CopilotV1 {
                        inner: typesafe_system_one_api(),
                    }) as Arc<dyn ProviderClassifier>,
                ),
            ]),
            api: ProviderApi::Map(api_map()),
            ..Default::default()
        }),
    })
}

/// Copilot serves its classifier APIs under `/v1` (`/v1/systemone`,
/// `/v1/decisions`), while its chat APIs have no version prefix. The login
/// replaces the catalog base URL with the account's endpoint, so the prefix is
/// added per request.
struct CopilotV1 {
    inner: Arc<dyn ProviderClassifier>,
}

impl ProviderClassifier for CopilotV1 {
    fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<&ClassifierOptions>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send + 'static>>
    {
        let mut model = model.clone();
        model.base_url = format!("{}/v1", model.base_url.trim_end_matches('/'));
        self.inner.classify(&model, context, options)
    }
}

/// Mixed-API dispatch table (github-copilot.ts:28-33).
fn api_map() -> HashMap<String, Arc<dyn ProviderStreams>> {
    HashMap::from([
        (
            ApiKind::ANTHROPIC_MESSAGES.to_owned(),
            Arc::new(AnthropicMessages) as Arc<dyn ProviderStreams>,
        ),
        (
            ApiKind::OPENAI_COMPLETIONS.to_owned(),
            Arc::new(OpenAiCompletions) as Arc<dyn ProviderStreams>,
        ),
        (
            ApiKind::OPENAI_RESPONSES.to_owned(),
            Arc::new(OpenAiResponses) as Arc<dyn ProviderStreams>,
        ),
    ])
}

/// The model IDs the OAuth login recorded from the account's `/models`
/// catalog under `key`, or `None` when the credential has no such list (API
/// key auth, or a login from before the list was recorded).
fn account_model_ids<'a>(
    credential: Option<&'a Credential>,
    key: &str,
) -> Option<HashSet<&'a str>> {
    let Credential::OAuth(credential) = credential? else {
        return None;
    };
    let ids = credential.extra.get(key)?.as_array()?;
    if !ids.iter().all(Value::is_string) {
        return None;
    }
    Some(ids.iter().filter_map(Value::as_str).collect())
}

/// `filterModels` (github-copilot.ts:19-27): only OAuth credentials carry an
/// `availableModelIds` list; anything else (or a malformed list) leaves the
/// catalog untouched.
fn filter_models(models: Vec<Model>, credential: Option<&Credential>) -> Vec<Model> {
    let Some(available) = account_model_ids(credential, "availableModelIds") else {
        return models;
    };
    models
        .into_iter()
        .filter(|model| available.contains(model.id.as_str()))
        .collect()
}

/// `filterAllModels` (v1.6.1, #12395): decision models are absent from the
/// account's picker catalog, so the login records them separately.
fn filter_all_models(
    models: Vec<crate::types::AnyModel>,
    credential: Option<&Credential>,
) -> Vec<crate::types::AnyModel> {
    let chat = account_model_ids(credential, "availableModelIds");
    let classifiers = account_model_ids(credential, "availableClassifierModelIds");
    models
        .into_iter()
        .filter(|model| match model {
            crate::types::AnyModel::Classifier(model) => classifiers
                .as_ref()
                .is_none_or(|available| available.contains(model.id.as_str())),
            other => chat
                .as_ref()
                .is_none_or(|available| available.contains(other.id())),
        })
        .collect()
}

/// Decorator adding `filter_models` to the [`create_provider`] output.
struct GithubCopilotProvider {
    inner: Arc<dyn Provider>,
}

impl Provider for GithubCopilotProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn base_url(&self) -> Option<&str> {
        self.inner.base_url()
    }

    fn headers(&self) -> Option<&ProviderHeaders> {
        self.inner.headers()
    }

    fn auth(&self) -> &ProviderAuth {
        self.inner.auth()
    }

    fn get_models(&self) -> Vec<Model> {
        self.inner.get_models()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        self.inner.get_models_shared()
    }

    fn get_all_models(&self) -> Vec<crate::types::AnyModel> {
        self.inner.get_all_models()
    }

    fn get_all_models_shared(&self) -> Arc<[crate::types::AnyModel]> {
        self.inner.get_all_models_shared()
    }

    fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<&ClassifierOptions>,
    ) -> Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send + 'static>>,
    > {
        self.inner.classify(model, context, options)
    }

    fn classifier(&self, api: &str) -> Option<Arc<dyn ProviderClassifier>> {
        self.inner.classifier(api)
    }

    fn filter_models(&self, models: Vec<Model>, credential: Option<&Credential>) -> Vec<Model> {
        filter_models(models, credential)
    }

    fn filter_all_models(
        &self,
        models: Vec<crate::types::AnyModel>,
        credential: Option<&Credential>,
    ) -> Vec<crate::types::AnyModel> {
        filter_all_models(models, credential)
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        self.inner.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        self.inner.stream_simple(model, context, options)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;
    use crate::auth::OAuthCredential;

    fn oauth_credential_with_available_ids(ids: Value) -> Credential {
        let mut extra = Map::new();
        extra.insert("availableModelIds".to_owned(), ids);
        Credential::OAuth(OAuthCredential {
            refresh: "r".to_owned(),
            access: "a".to_owned(),
            expires: i64::MAX,
            extra,
        })
    }

    #[test]
    fn api_map_covers_the_three_catalog_apis() {
        let map = api_map();
        for key in [
            ApiKind::ANTHROPIC_MESSAGES,
            ApiKind::OPENAI_COMPLETIONS,
            ApiKind::OPENAI_RESPONSES,
        ] {
            assert!(map.contains_key(key), "missing dispatch key {key}");
        }
        assert_eq!(map.len(), 3);
        // Every catalog model dispatches to a map entry.
        for model in crate::generated::get_builtin_chat_models("github-copilot") {
            assert!(
                map.contains_key(model.api.as_str()),
                "catalog model {} has undispatched api {}",
                model.id,
                model.api
            );
        }
    }

    #[test]
    fn filter_models_only_narrows_for_oauth_with_valid_ids() {
        let provider = github_copilot_provider();
        let models = provider.get_models();
        assert!(!models.is_empty());

        // No credential / api-key credential / missing or malformed
        // availableModelIds: catalog untouched.
        assert_eq!(provider.filter_models(models.clone(), None), models);
        let api_key = Credential::ApiKey(crate::auth::ApiKeyCredential {
            key: Some("k".to_owned()),
            env: None,
        });
        assert_eq!(
            provider.filter_models(models.clone(), Some(&api_key)),
            models
        );
        let malformed = oauth_credential_with_available_ids(serde_json::json!("not-an-array"));
        assert_eq!(
            provider.filter_models(models.clone(), Some(&malformed)),
            models
        );
        let mixed_types = oauth_credential_with_available_ids(serde_json::json!(["gpt-4o", 42]));
        assert_eq!(
            provider.filter_models(models.clone(), Some(&mixed_types)),
            models
        );

        // Valid list narrows to the intersection, preserving catalog order.
        let first = models[0].id.clone();
        let valid = oauth_credential_with_available_ids(serde_json::json!([first, "ghost"]));
        let filtered = provider.filter_models(models.clone(), Some(&valid));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, models[0].id);
    }

    #[test]
    fn classifier_stays_available_when_oauth_lists_only_chat_models() {
        let provider = github_copilot_provider();
        let all = provider.get_all_models();
        assert!(all.iter().any(|model| matches!(
            model,
            crate::types::AnyModel::Classifier(classifier)
                if classifier.id == "microsoft-decision-1"
        )));
        let credential = oauth_credential_with_available_ids(serde_json::json!(["gpt-6.1-sol"]));
        let filtered = provider.filter_all_models(all, Some(&credential));
        assert!(filtered.iter().any(|model| matches!(
            model,
            crate::types::AnyModel::Classifier(classifier)
                if classifier.id == "microsoft-decision-1"
        )));
    }
}
