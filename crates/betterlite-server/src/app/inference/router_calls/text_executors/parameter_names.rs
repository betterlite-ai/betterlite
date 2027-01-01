use betterlite_bedrock::marengo_embeddings::params as marengo;
use betterlite_models::projections::parameter_names::EMBEDDING_PARAMETER_NAMES;
use betterlite_openai::codestral_records::options::SUPPORTED_PARAMS as FIM_PARAMS;
use betterlite_openai::infinity_embedding::SUPPORTED_OPENAI_PARAMS as INFINITY_PARAMS;
use betterlite_openai::text_completion_execution::request::accepts;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_openai::text_completion_request::{
    CUSTOM_PROMPT_PARAMS, extra_body::EXTRA_BODY_PARAMS,
};

pub(super) fn excluded(name: &str, drop_credentials: bool) -> bool {
    match name {
        "api_key"
        | "api_base"
        | "model_info"
        | "litellm_metadata"
        | "num_retries"
        | "router_settings_override"
        | "_router_weights"
        | "fallbacks"
        | "context_window_fallbacks"
        | "content_policy_fallbacks"
        | "secret_fields"
        | "proxy_server_request" => true,
        "aws_access_key_id"
        | "aws_secret_access_key"
        | "aws_session_token"
        | "aws_web_identity_token"
        | "azure_ad_token"
        | "client_secret"
        | "azure_password" => drop_credentials,
        _ => false,
    }
}

pub(super) fn provider_option(name: &str) -> bool {
    const EMBEDDING_OPTIONS: &str = "task_type truncate output_dimensionality title auto_truncate \
        embeddingDimension embeddingPurpose embedding_dimension embeddingTypes embedding_types normalize wait_for_model use_cache top_k \
        min_length max_length output_dimension max_time repetition_penalty model_id output_s3_uri";
    name == "prompt"
        || EMBEDDING_PARAMETER_NAMES.contains(&name)
        || INFINITY_PARAMS.contains(&name)
        || marengo::MARENGO_SHARED_PARAMS.contains(&name)
        || marengo::MARENGO_2_7_ONLY_PARAMS.contains(&name)
        || accepts(name)
        || SUPPORTED_PARAMS.contains(&name)
        || FIM_PARAMS.contains(&name)
        || CUSTOM_PROMPT_PARAMS.contains(&name)
        || EXTRA_BODY_PARAMS.contains(&name)
        || EMBEDDING_OPTIONS.split_whitespace().any(|key| key == name)
}
