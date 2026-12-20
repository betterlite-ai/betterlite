use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::identity::provider_id::ProviderId;
use secrecy::ExposeSecret as _;

use crate::passthrough_azure_milvus::AzureMilvusDeps;
use crate::passthrough_openai_routes::helpers::internal_error;
use crate::passthrough_openai_routes::{OpenAiPassThroughArgs, openai_pass_through};

const MISSING_AZURE_BASE: &str =
    "Required 'AZURE_API_BASE' in environment to make pass-through calls to Azure.";
const MISSING_AZURE_KEY: &str =
    "Required 'AZURE_API_KEY' in environment to make pass-through calls to Azure.";

pub(super) async fn azure_fallthrough(
    endpoint: &str,
    request: Request,
    response: Response,
    key: &UserAPIKeyAuth,
    deps: &AzureMilvusDeps,
) -> Response {
    let base_target_url = match deps.credentials.secrets.secret_str("AZURE_API_BASE").await {
        Ok(Some(base)) => base,
        Ok(None) => return internal_error(MISSING_AZURE_BASE),
        Err(error) => return internal_error(&error.to_string()),
    };
    let api_key = match deps.credentials.get_credentials("azure", None).await {
        Ok(Some(api_key)) => api_key,
        Ok(None) => return internal_error(MISSING_AZURE_KEY),
        Err(error) => return internal_error(&error.to_string()),
    };
    openai_pass_through(OpenAiPassThroughArgs {
        endpoint,
        request,
        response,
        key,
        handler: Arc::clone(&deps.handler),
        base_target_url: base_target_url.expose_secret(),
        api_key: Some(&api_key),
        provider: ProviderId::Azure,
        extra_headers: None,
    })
    .await
}
