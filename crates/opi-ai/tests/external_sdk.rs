//! SDK assembly tests through consumer-facing Models APIs and controlled peers.

#[path = "external_sdk/chat_matrix.rs"]
mod chat_matrix;
#[path = "external_sdk/chat_requests.rs"]
mod chat_requests;
#[path = "external_sdk/classifier_and_images.rs"]
mod classifier_and_images;
#[path = "external_sdk/fixtures.rs"]
mod fixtures;
#[path = "external_sdk/models_contract.rs"]
mod models_contract;
#[path = "external_sdk/paired_builtin_routes.rs"]
mod paired_builtin_routes;
#[path = "external_sdk/paired_context_estimate.rs"]
mod paired_context_estimate;
#[path = "external_sdk/paired_copilot_headers.rs"]
mod paired_copilot_headers;
#[path = "external_sdk/paired_entry_behavior.rs"]
mod paired_entry_behavior;
#[path = "external_sdk/paired_image_classifiers.rs"]
mod paired_image_classifiers;
#[path = "external_sdk/paired_mistral.rs"]
mod paired_mistral;
#[path = "external_sdk/paired_models_dispatch.rs"]
mod paired_models_dispatch;
#[path = "external_sdk/paired_overflow.rs"]
mod paired_overflow;
#[path = "external_sdk/paired_pi_messages.rs"]
mod paired_pi_messages;
#[path = "external_sdk/paired_request_utilities.rs"]
mod paired_request_utilities;
#[path = "external_sdk/paired_transcript.rs"]
mod paired_transcript;
#[path = "external_sdk/provider_dependencies.rs"]
mod provider_dependencies;
#[path = "support/tls_fixtures.rs"]
#[allow(dead_code)]
mod tls_fixtures;
