use std::mem;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::VgwRouteDeps;
use super::body::request_data;
use super::request::body_read_failure;
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use crate::passthrough_route_helpers::router_relay::RouterPassthrough;
use crate::saml_entrypoints::error::internal_error;

pub(super) struct GigaRouterCall<'call> {
    pub(super) model: &'call str,
    pub(super) endpoint: &'call str,
    pub(super) request: &'call mut Request,
    pub(super) body: &'call JsonObject,
}

// handle_gigachat_passthrough_router_model: one ordered record, then the common passthrough processing
pub(super) async fn gigachat_router_model<P>(
    deps: &VgwRouteDeps<P>,
    call: GigaRouterCall<'_>,
    auth: &UserAPIKeyAuth,
    response: Response,
) -> Response
where
    P: PassthroughProcessor<UserAPIKeyAuth, Arc<dyn RouterPassthrough>> + Send + Sync,
    P::Error: IntoResponse,
{
    let record = match router_record(
        &mut *call.request,
        call.body,
        call.model,
        call.endpoint,
        auth,
    )
    .await
    {
        Ok(record) => record,
        Err(failure) => return failure,
    };
    let streaming = is_truthy(call.body.get("stream"));
    let request = mem::take(call.request);
    let (parts, _body) = request.into_parts();
    let (response_parts, _response_body) = response.into_parts();
    let passthrough = PassthroughCall {
        record,
        request: parts,
        response_headers: response_parts.headers,
        key: auth.clone(),
        router: deps.router.clone(),
        model: Some(call.model.to_owned()),
    };
    match deps.processor.process_passthrough(passthrough).await {
        Ok(mut answer) => {
            if streaming && !answer.headers().contains_key(header::CONTENT_TYPE) {
                answer.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream; charset=utf-8"),
                );
            }
            answer
        }
        Err(error) => error.into_response(),
    }
}

async fn router_record(
    request: &mut Request,
    body: &JsonObject,
    model: &str,
    endpoint: &str,
    auth: &UserAPIKeyAuth,
) -> Result<IndexMap<String, JsonValue>, Response> {
    let data = match request_data(request).await {
        Ok(data) => data,
        Err(error) => return Err(body_read_failure(error)),
    };
    let mut record: IndexMap<String, JsonValue> = data.into_iter().collect();
    if let Err(response) = merge_principal_metadata(&mut record, auth) {
        return Err(response);
    }
    tracing::debug!(
        "Gigachat router passthrough: model='{}', endpoint='{}', streaming={}",
        model,
        endpoint,
        is_truthy(body.get("stream"))
    );
    record_route_fields(
        &mut record,
        model,
        request.method().as_str(),
        endpoint,
        body,
    );
    for name in CREDENTIAL_KEYS {
        record.shift_remove(name);
    }
    Ok(record)
}

const CREDENTIAL_KEYS: [&str; 5] = [
    "gigachat_auth_url",
    "gigachat_access_token",
    "gigachat_scope",
    "api_base",
    "api_key",
];

// LiteLLM's ordered assignments after the caller's fields: model already sits in its parsed position
fn record_route_fields(
    record: &mut IndexMap<String, JsonValue>,
    model: &str,
    method: &str,
    endpoint: &str,
    body: &JsonObject,
) {
    record.insert("model".to_owned(), JsonValue::String(model.to_owned()));
    record.insert("method".to_owned(), JsonValue::String(method.to_owned()));
    record.insert(
        "endpoint".to_owned(),
        JsonValue::String(endpoint.to_owned()),
    );
    record.insert(
        "json".to_owned(),
        JsonValue::Object(body.clone().into_iter().collect()),
    );
    record.insert(
        "custom_llm_provider".to_owned(),
        JsonValue::String("gigachat".to_owned()),
    );
}

// the four auth metadata keys win over the caller's metadata object; any other metadata value is replaced
fn merge_principal_metadata(
    record: &mut IndexMap<String, JsonValue>,
    auth: &UserAPIKeyAuth,
) -> Result<(), Response> {
    let principal: PrincipalFacts = match serde_json::to_value(auth)
        .and_then(serde_json::from_value)
    {
        Ok(principal) => principal,
        Err(error) => {
            tracing::error!(%error, "the authenticated key could not be read as principal facts");
            return Err(internal_error());
        }
    };
    let mut merged = match record.get("metadata") {
        Some(JsonValue::Object(object)) => object.clone(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => JsonMap::new(),
    };
    for (name, value) in [
        ("user_api_key_user_id", principal.user_id),
        ("user_api_key_team_id", principal.team_id),
        ("user_api_key_org_id", principal.org_id),
        ("agent_id", principal.agent_id),
    ] {
        if let Some(text) = value {
            merged.insert(name.to_owned(), JsonValue::String(text));
        }
    }
    record.insert("metadata".to_owned(), JsonValue::Object(merged));
    Ok(())
}
