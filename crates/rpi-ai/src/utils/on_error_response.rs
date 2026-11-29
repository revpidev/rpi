//! Error-response callbacks for the provider retry policy (v1.6.1, #12376).
//!
//! The adapters' SDK-level `onResponse` hooks see successful responses only;
//! `retryProviderRequest` rejects non-2xx responses before they reach the
//! caller, so this module lifts the per-attempt error response into the same
//! callback shape. Coverage depends on the provider and transport: some report
//! empty headers or only some responses, matching upstream.

use std::sync::Arc;

use crate::types::{
    ClassifierModel, ClassifierOnResponseCallback, ImagesModel, ImagesOnResponseCallback, Model,
    OnResponseCallback,
};
use crate::utils::provider_retry::ErrorResponseCallback;

/// Wraps a chat `on_response` callback for the retry policy.
pub fn stream_error_callback(
    on_response: Option<&OnResponseCallback>,
    model: &Model,
) -> Option<ErrorResponseCallback> {
    let callback = on_response?.clone();
    let model = model.clone();
    Some(Arc::new(move |response| {
        let callback = callback.clone();
        let model = model.clone();
        Box::pin(async move { callback(response, &model).await })
    }))
}

/// Wraps an image-generation `on_response` callback for the retry policy.
pub fn images_error_callback(
    on_response: Option<&ImagesOnResponseCallback>,
    model: &ImagesModel,
) -> Option<ErrorResponseCallback> {
    let callback = on_response?.clone();
    let model = model.clone();
    Some(Arc::new(move |response| {
        let callback = callback.clone();
        let model = model.clone();
        Box::pin(async move { callback(response, &model).await })
    }))
}

/// Wraps a classifier `on_response` callback for the retry policy.
pub fn classifier_error_callback(
    on_response: Option<&ClassifierOnResponseCallback>,
    model: &ClassifierModel,
) -> Option<ErrorResponseCallback> {
    let callback = on_response?.clone();
    let model = model.clone();
    Some(Arc::new(move |response| {
        let callback = callback.clone();
        let model = model.clone();
        Box::pin(async move { callback(response, &model).await })
    }))
}
