use std::sync::Arc;

use axum::Json;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_models::identity::provider_id::ProviderId;

use super::AzureIndexPart;
use crate::passthrough_azure_milvus::{AzureMilvusDeps, DetailBody, VectorProvider, store_params};
use crate::passthrough_openai_routes::helpers::internal_error;
use crate::passthrough_openai_routes::{OpenAiPassThroughArgs, openai_pass_through};

const PROVIDER_CONFIG_MISSING: &str = "Provider config not found for Azure AI";
const STORE_REGISTRY_MISSING: &str = "Vector store registry not found";

struct AzureForward<'call> {
    deps: &'call AzureMilvusDeps,
    name: &'call str,
    endpoint: &'call str,
    request: Request,
    response: Response,
    key: &'call UserAPIKeyAuth,
    store: &'call ManagedVectorStore,
}

pub(super) async fn azure_index_part(call: AzureIndexPart<'_>) -> Response {
    if !call.deps.provider.has_config(VectorProvider::AzureAi) {
        return internal_error(PROVIDER_CONFIG_MISSING);
    }
    if !call.deps.registry.has_store_registry() {
        return internal_error(STORE_REGISTRY_MISSING);
    }
    if let Err(error) = call.deps.access.check_index_endpoint(
        VectorProvider::AzureAi,
        call.name,
        &call.request,
        call.key,
    ) {
        let status =
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (
            status,
            Json(DetailBody {
                detail: &error.detail,
            }),
        )
            .into_response();
    }
    let Some(index) = call.deps.registry.index_by_name(call.name) else {
        return internal_error(&format!("Vector store index not found for {}", call.name));
    };
    let Some(store) = call.deps.registry.store_by_name(&index.vector_store_name) else {
        return internal_error(&format!(
            "Vector store not found for {}",
            index.vector_store_name
        ));
    };
    if let Err(error) = call.deps.access.assert_store_access(&store, call.key).await {
        let status =
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (
            status,
            Json(DetailBody {
                detail: &error.detail,
            }),
        )
            .into_response();
    }
    azure_openai_forward(AzureForward {
        deps: call.deps,
        name: call.name,
        endpoint: call.endpoint,
        request: call.request,
        response: call.response,
        key: call.key,
        store: &store,
    })
    .await
}

async fn azure_openai_forward(forward: AzureForward<'_>) -> Response {
    let params = store_params(forward.store);
    let extra_headers = match forward
        .deps
        .provider
        .auth_headers(VectorProvider::AzureAi, &params)
    {
        Ok(headers) => headers,
        Err(error) => return internal_error(&error.to_string()),
    };
    let Some(base_target_url) = params.api_base.as_deref() else {
        return internal_error(&format!("API base not found for {}", forward.name));
    };
    openai_pass_through(OpenAiPassThroughArgs {
        endpoint: forward.endpoint,
        request: forward.request,
        response: forward.response,
        key: forward.key,
        handler: Arc::clone(&forward.deps.handler),
        base_target_url,
        api_key: None,
        provider: ProviderId::AzureAi,
        extra_headers: Some(&extra_headers),
    })
    .await
}
