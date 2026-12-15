//! Port of `packages/ai/src/providers/baseten.ts` @ pi `c1019d920` / `4181f66`.
//!
//! Baseten is an OpenAI-compatible provider serving hosted open models
//! (DeepSeek, Kimi, GLM, Nemotron, etc.) at `https://inference.baseten.co/v1`.
//!
//! The `thinkingFormat: "baseten"` toggle logic, `chatTemplateArgs` compat
//! field, and `status === "deprecated"` model filtering are baked into the
//! vendored catalog by the upstream generator's `processBasetenModels()`
//! (`generate-models.ts:1131-1223`); the factory just passes catalog models
//! through. The baseten thinking branch in the completions adapter
//! (`openai_completions.rs::apply_thinking_params`) consumes those fields.

use std::collections::HashMap;
use std::sync::Arc;

use crate::api::openai_completions::OpenAiCompletions;
use crate::api::typesafe_system_one::{TYPESAFE_SYSTEM_ONE_API, typesafe_system_one_api};
use crate::auth::{ProviderAuth, env_api_key_auth};
use crate::models::{CreateProviderOptions, Provider, ProviderApi, create_provider};

/// `basetenProvider()`.
pub fn baseten_provider() -> Arc<dyn Provider> {
    create_provider(CreateProviderOptions {
        id: "baseten".to_owned(),
        name: Some("Baseten".to_owned()),
        base_url: Some("https://inference.baseten.co/v1".to_owned()),
        headers: None,
        auth: ProviderAuth {
            api_key: Some(Arc::new(env_api_key_auth(
                "Baseten API key",
                &["BASETEN_API_KEY"],
            ))),
            oauth: None,
        },
        shared_all_models: Some(crate::generated::get_builtin_all_models_shared("baseten")),
        // Baseten serves TypeSafe's System One protocol at /v1/systemone
        // (v1.10.0 #12712).
        classifiers: HashMap::from([(
            TYPESAFE_SYSTEM_ONE_API.to_owned(),
            typesafe_system_one_api(),
        )]),
        api: ProviderApi::Single(Arc::new(OpenAiCompletions)),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::typesafe_system_one::TYPESAFE_SYSTEM_ONE_API;

    #[test]
    fn registers_typesafe_system_one_classifier() {
        let provider = baseten_provider();
        assert!(
            provider.classifier(TYPESAFE_SYSTEM_ONE_API).is_some(),
            "baseten must dispatch typesafe-system-one classifiers"
        );
        let classifiers: Vec<_> = provider
            .get_all_models()
            .into_iter()
            .filter(|model| model.model_type() == crate::types::ModelType::Classifier)
            .collect();
        assert_eq!(classifiers.len(), 5);
        for model in classifiers {
            assert_eq!(model.api().as_str(), TYPESAFE_SYSTEM_ONE_API);
        }
    }
}
