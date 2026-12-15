//! Legacy `openrouter` image-generation provider factory (rpi-only legacy
//! subsystem, deviation D-037; upstream removed this factory in v1.10.0).
//!
//! The legacy image catalog (`images/generated.rs`) holds the old
//! chat-completions image models, so the factory dispatches through the
//! renamed `openrouter-chat-images` adapter.

use std::sync::Arc;

use crate::api::openrouter_chat_images::openrouter_chat_images_api;
use crate::auth::oauth::openrouter_oauth;
use crate::auth::{ProviderAuth, env_api_key_auth};
use crate::images::image_models::get_image_models;
use crate::images::images_models::{
    CreateImagesProviderOptions, ImagesProvider, create_images_provider,
};

/// `openrouterImagesProvider()`.
pub fn openrouter_images_provider() -> Arc<dyn ImagesProvider> {
    create_images_provider(CreateImagesProviderOptions {
        id: "openrouter".to_owned(),
        name: Some("OpenRouter".to_owned()),
        auth: ProviderAuth {
            api_key: Some(Arc::new(env_api_key_auth(
                "OpenRouter API key",
                &["OPENROUTER_API_KEY"],
            ))),
            oauth: Some(openrouter_oauth()),
        },
        models: get_image_models("openrouter"),
        refresh_models: None,
        api: openrouter_chat_images_api(),
    })
}
