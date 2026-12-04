//! Consolidated integration test binary for `rpi-ai` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod auth_oauth_resolve;
mod classify_images_execution;
mod client_identity;
mod compat_matrix;
mod contract_adapters;
mod contract_anthropic_federation;
mod contract_azure_openai_responses;
mod contract_bedrock_converse_stream;
mod contract_google_generative_ai;
mod contract_google_vertex;
mod contract_mistral_conversations;
mod contract_openai_codex_responses;
mod contract_openai_decisions;
mod contract_openai_responses_usage_limit;
mod contract_rpi_messages;
mod fetch_option;
mod image_catalog;
mod images;
mod live_smoke;
mod model_catalog;
mod oauth_codex_openrouter;
mod oauth_copilot_radius;
mod oauth_kimi_xai;
mod oauth_meta;
mod providers_group_a;
mod providers_group_b;
mod providers_group_c;
mod providers_group_d;
mod request_auth;
mod stream_idle_timeout;
