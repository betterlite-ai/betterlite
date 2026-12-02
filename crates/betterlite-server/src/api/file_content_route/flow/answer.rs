use axum::response::Response;
use betterlite_core::api::file_content_route::{
    ContentLifecycleError, ErrorEnvelope, status_error_envelope,
};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{ModelGrant, RoutingOutcome};
use betterlite_core::api::model_credentials::{TrustedCredentials, prepare_data_with_credentials};
use betterlite_error::proxy_exception::{ProxyException, openai_error_type_for};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::super::ports::{ContentHooks, OpenCall, OpenFailure, OpenedContent};
use super::super::reply::{buffered_response, envelope_response};
use super::super::state::{Caller, FileContentState};
use super::Chosen;
use super::stream;

const EXCEPTION_TEMPLATE: &str =
    "litellm.proxy.proxy_server.retrieve_file_content(): Exception occured - ";

// the buffered call: model-routed credentials first, the provider hint otherwise, then the status and the raw bytes
pub(super) async fn buffered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    file_id: &str,
    chosen: &Chosen<'_>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let (call_file_id, call_provider, trusted) = if chosen.outcome.use_model_routing {
        match routed_call(data, file_id, chosen.outcome) {
            Ok(parts) => parts,
            Err(envelope) => {
                return refuse(state.hooks.as_ref(), caller, data, envelope).await;
            }
        }
    } else {
        (file_id.to_owned(), chosen.provider.to_owned(), None)
    };
    let call = OpenCall {
        file_id: call_file_id,
        provider: call_provider,
        data: data.clone(),
        stream: false,
        trusted,
    };
    open_answered(state, caller, call, data.clone()).await
}

// get_credentials_for_model's provider and id replace the file id and the provider hint, and the model is logged
fn routed_call(
    data: &mut JsonObject,
    file_id: &str,
    outcome: &RoutingOutcome,
) -> Result<(String, String, Option<TrustedCredentials>), ErrorEnvelope> {
    let Some(credentials) = outcome.credentials.as_ref() else {
        return Err(ErrorEnvelope::new(
            500,
            String::from("the model credentials are missing"),
            openai_error_type_for(500).to_owned(),
        ));
    };
    let Some(credentials_provider) = text(credentials, "custom_llm_provider") else {
        return Err(ErrorEnvelope::new(
            500,
            String::from("the model credentials have no custom_llm_provider"),
            openai_error_type_for(500).to_owned(),
        ));
    };
    let trusted =
        prepare_data_with_credentials(data, credentials, outcome.original_file_id.as_deref(), true);
    let used = outcome.model.as_deref().unwrap_or_default();
    match outcome.original_file_id.as_deref() {
        Some(original) => tracing::debug!(
            "Retrieved file content using model: {used}, file_id: {file_id} -> {original}"
        ),
        None => tracing::debug!("Retrieved file content using model: {used}"),
    }
    Ok((
        outcome
            .original_file_id
            .clone()
            .unwrap_or_else(|| file_id.to_owned()),
        credentials_provider.to_owned(),
        trusted,
    ))
}

// both calls answer the same way: a failure envelope or the opened content, after the status the handler enqueues
pub(super) async fn open_answered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    call: OpenCall,
    failure_data: JsonObject,
) -> Response {
    match state.opener.open(call).await {
        Ok(OpenedContent::Buffered(reply)) => {
            buffered_answered(state, caller, &failure_data, reply)
        }
        Ok(OpenedContent::Streamed(reply)) => {
            stream::streamed_response(state, caller, failure_data, *reply)
        }
        Ok(OpenedContent::MissingResponse(display)) => {
            state.hooks.success_status(call_id(&failure_data));
            let envelope = ContentLifecycleError::InvalidResponse { response: display }.envelope();
            refuse(state.hooks.as_ref(), caller, &failure_data, envelope).await
        }
        Err(error) => {
            let envelope = open_envelope(error);
            refuse(state.hooks.as_ref(), caller, &failure_data, envelope).await
        }
    }
}

fn buffered_answered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &JsonObject,
    reply: super::ports::BufferedReply,
) -> Response {
    // update_request_status is enqueued before response.response is validated
    state.hooks.success_status(call_id(data));
    buffered_response(reply)
}

fn call_id(data: &JsonObject) -> &str {
    match data.get("litellm_call_id") {
        Some(Json::Text(text)) => text.as_str(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => "",
    }
}

fn open_envelope(error: OpenFailure) -> ErrorEnvelope {
    match error {
        OpenFailure::Status(status) => status_error_envelope(&status),
        OpenFailure::Failure(message) => {
            ErrorEnvelope::new(500, message, openai_error_type_for(500).to_owned())
        }
    }
}

pub(super) async fn refuse(
    hooks: &dyn ContentHooks,
    caller: &Caller<'_>,
    data: &JsonObject,
    envelope: ErrorEnvelope,
) -> Response {
    hooks
        .post_call_failure(data, caller.auth, &envelope.message)
        .await;
    tracing::error!("{EXCEPTION_TEMPLATE}{}", envelope.message);
    tracing::debug!(
        exception = envelope.message.as_str(),
        "file content traceback"
    );
    envelope_response(&envelope)
}

fn text<'object>(object: &'object JsonObject, field: &str) -> Option<&'object str> {
    match object.get(field)? {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
