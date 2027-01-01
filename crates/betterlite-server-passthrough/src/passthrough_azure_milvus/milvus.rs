use axum::Json;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_error::envelope::DetailBody;
use betterlite_models::decisions::Json as DecisionJson;

use super::{
    AzureMilvusDeps, VectorProvider, VectorStoreIndex, access_response, body_error_response,
    store_params,
};
use crate::passthrough_openai_routes::helpers::{header_map, internal_error};
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

const MISSING_MILVUS_CONFIG: &str = "Unable to find Milvus vector store config.";
const MISSING_MILVUS_REGISTRIES: &str =
    "Unable to find Milvus vector store index registry or vector store registry.";

struct MilvusForward<'call> {
    deps: &'call AzureMilvusDeps,
    endpoint: &'call str,
    request: Request,
    response: Response,
    key: &'call UserAPIKeyAuth,
    store: &'call ManagedVectorStore,
}

pub async fn milvus_proxy_route(
    endpoint: &str,
    mut request: Request,
    response: Response,
    key: &UserAPIKeyAuth,
    deps: &AzureMilvusDeps,
) -> Response {
    if !deps.provider.has_config(VectorProvider::Milvus) {
        let detail = DetailBody {
            detail: MISSING_MILVUS_CONFIG,
        };
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(detail)).into_response();
    }
    let mut body = match deps.body.request_body(&mut request).await {
        Ok(body) => body,
        Err(error) => return body_error_response(&error),
    };
    let collection = match milvus_collection(&body) {
        Ok(name) => name.to_owned(),
        Err(refusal) => return *refusal,
    };
    let store = match milvus_target(deps, &collection, &mut request, &mut body, key).await {
        Ok(store) => store,
        Err(refusal) => return *refusal,
    };
    forward_milvus(MilvusForward {
        deps,
        endpoint,
        request,
        response,
        key,
        store: &store,
    })
    .await
}

fn milvus_collection(body: &JsonObject) -> Result<&str, Box<Response>> {
    let Some(value) = body.get("collectionName") else {
        return Err(Box::new(missing_collection(body)));
    };
    let Some(name) = value.as_str() else {
        if value.is_null() {
            return Err(Box::new(missing_collection(body)));
        }
        let text = value.to_string();
        let type_name = if value.is_boolean() {
            "bool"
        } else if value.is_number() {
            if text.contains(['.', 'e', 'E']) {
                "float"
            } else {
                "int"
            }
        } else if value.is_array() {
            "list"
        } else {
            "dict"
        };
        let detail = format!("collectionName must be a string. Got {type_name}");
        return Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: detail.as_str(),
                }),
            )
                .into_response(),
        ));
    };
    if name.is_empty() {
        return Err(Box::new(missing_collection(body)));
    }
    Ok(name)
}

fn missing_collection(body: &JsonObject) -> Response {
    let text = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_owned());
    let detail = format!("Collection name is required. Got {text}");
    (
        StatusCode::BAD_REQUEST,
        Json(DetailBody {
            detail: detail.as_str(),
        }),
    )
        .into_response()
}

async fn milvus_target(
    deps: &AzureMilvusDeps,
    collection: &str,
    request: &mut Request,
    body: &mut JsonObject,
    key: &UserAPIKeyAuth,
) -> Result<ManagedVectorStore, Box<Response>> {
    let index = milvus_index_record(deps, collection, request, key)?;
    let vector_store_name = index.vector_store_name;
    let renamed =
        serde_json::to_value(DecisionJson::Text(index.vector_store_index)).unwrap_or_default();
    body.insert("collectionName".to_owned(), renamed);
    deps.body.set_parsed_body(request, body);
    milvus_store_record(deps, &vector_store_name, key).await
}

fn milvus_index_record(
    deps: &AzureMilvusDeps,
    collection: &str,
    request: &Request,
    key: &UserAPIKeyAuth,
) -> Result<VectorStoreIndex, Box<Response>> {
    if !deps.registry.has_index_registry() || !deps.registry.has_store_registry() {
        let detail = DetailBody {
            detail: MISSING_MILVUS_REGISTRIES,
        };
        return Err(Box::new(
            (StatusCode::INTERNAL_SERVER_ERROR, Json(detail)).into_response(),
        ));
    }
    if !deps.registry.is_index(collection) {
        let detail = format!(
            "Collection {collection} is not a litellm managed vector store index. Only litellm managed vector store indexes are supported."
        );
        return Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: detail.as_str(),
                }),
            )
                .into_response(),
        ));
    }
    if let Err(error) =
        deps.access
            .check_index_endpoint(VectorProvider::Milvus, collection, request, key)
    {
        return Err(Box::new(access_response(&error)));
    }
    let Some(index) = deps.registry.index_by_name(collection) else {
        return Err(Box::new(internal_error(&format!(
            "Vector store index not found for {collection}"
        ))));
    };
    Ok(index)
}

async fn milvus_store_record(
    deps: &AzureMilvusDeps,
    vector_store_name: &str,
    key: &UserAPIKeyAuth,
) -> Result<ManagedVectorStore, Box<Response>> {
    let Some(store) = deps.registry.store_by_name(vector_store_name) else {
        return Err(Box::new(internal_error(&format!(
            "Vector store not found for {vector_store_name}"
        ))));
    };
    if let Err(error) = deps.access.assert_store_access(&store, key).await {
        return Err(Box::new(access_response(&error)));
    }
    Ok(store)
}

async fn milvus_route(
    deps: &AzureMilvusDeps,
    store: &ManagedVectorStore,
    endpoint: &str,
) -> Result<(HeaderMap, String), Box<Response>> {
    let params = store_params(store);
    let extra_headers = deps
        .provider
        .auth_headers(VectorProvider::Milvus, &params)
        .map_err(|error| Box::new(internal_error(&error.to_string())))?;
    let base_target_url = deps
        .provider
        .complete_url(VectorProvider::Milvus, &params)
        .await
        .map_err(|error| Box::new(internal_error(&error.to_string())))?;
    let target = deps
        .provider
        .target_url(&base_target_url, endpoint)
        .map_err(|error| Box::new(internal_error(&error.to_string())))?;
    let custom_headers =
        header_map(&extra_headers).map_err(|error| Box::new(internal_error(&error.to_string())))?;
    Ok((custom_headers, target))
}

async fn forward_milvus(forward: MilvusForward<'_>) -> Response {
    let (custom_headers, target) =
        match milvus_route(forward.deps, forward.store, forward.endpoint).await {
            Ok(route) => route,
            Err(refusal) => return *refusal,
        };
    let mut request = forward.request;
    forward
        .deps
        .handler
        .call_route(
            RouteParams {
                endpoint: forward.endpoint.to_owned(),
                target,
                custom_headers,
                is_streaming_request: false,
                custom_llm_provider: None,
            },
            RouteCall {
                request: &mut request,
                response: forward.response,
                key: forward.key,
            },
        )
        .await
}
