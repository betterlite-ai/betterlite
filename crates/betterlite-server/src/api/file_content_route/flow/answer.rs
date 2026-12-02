use axum::response::Response;
use betterlite_core::api::file_content_route::{
    ContentLifecycleError, ErrorEnvelope, status_error_envelope,
};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{ModelGrant, RoutingOutcome};
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use tokio_util::task::TaskTracker;

use super::super::catalog::CredentialSecret;
use super::super::open::text;
use super::super::ports::{BufferedReply, ContentHooks, OpenCall, OpenFailure, OpenedContent};
use super::super::reply::{buffered_response, envelope_response};
use super::super::state::FileContentState;
use super::stream;
use super::{Chosen, ContentRequest};
use crate::api::vector_file_resolution::Caller;

const EXCEPTION_TEMPLATE: &str =
    "litellm.proxy.proxy_server.retrieve_file_content(): Exception occured - ";

// the buffered call: model-routed credentials first, the provider hint otherwise, then the status and the raw bytes
pub(super) async fn buffered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    request: &ContentRequest<'_>,
    chosen: &Chosen<'_>,
    team_credentials: Option<TrustedCredentials>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + CredentialSecret + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let (call_file_id, call_provider, trusted) = if chosen.outcome.use_model_routing {
        match routed_call(
            state.catalog.as_deref(),
            data,
            request.file_id,
            chosen.outcome,
        ) {
            Ok(parts) => parts,
            Err(envelope) => {
                return refuse(state.hooks.as_ref(), caller, data, envelope).await;
            }
        }
    } else {
        (
            request.file_id.to_owned(),
            chosen.provider.to_owned(),
            team_credentials,
        )
    };
    let call = OpenCall {
        file_id: call_file_id,
        provider: call_provider,
        data: data.clone(),
        stream: false,
        trusted,
    };
    open_answered(state, caller, call, data.clone(), &request.tasks).await
}

// get_credentials_for_model's provider and id replace the file id and the provider hint, and the model is logged
fn routed_call<Catalog>(
    catalog: Option<&Catalog>,
    data: &mut JsonObject,
    file_id: &str,
    outcome: &RoutingOutcome,
) -> Result<(String, String, Option<TrustedCredentials>), ErrorEnvelope>
where
    Catalog: CredentialSecret,
{
    let Some(credentials) = outcome.credentials.as_ref() else {
        return Err(ErrorEnvelope::new(
            500,
            String::from("the model credentials are missing"),
        ));
    };
    let Some(credentials_provider) = text(credentials, "custom_llm_provider") else {
        return Err(ErrorEnvelope::new(
            500,
            String::from("the model credentials have no custom_llm_provider"),
        ));
    };
    let mut trusted =
        prepare_data_with_credentials(data, credentials, outcome.original_file_id.as_deref(), true);
    let used = outcome.model.as_deref().unwrap_or_default();
    if let Some(secret) = catalog.and_then(|source| source.secret_for(used)) {
        let snapshot = trusted.get_or_insert_default();
        snapshot.values.insert(String::from("api_key"), secret);
    }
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
    tasks: &TaskTracker,
) -> Response {
    match state.opener.open(call).await {
        Ok(OpenedContent::Buffered(reply)) => {
            buffered_answered(state, caller, &failure_data, reply)
        }
        Ok(OpenedContent::Streamed(reply)) => {
            stream::streamed_response(state, caller, failure_data, *reply, tasks)
        }
        Ok(OpenedContent::MissingResponse(display)) => {
            state
                .hooks
                .success_status(text(&failure_data, "litellm_call_id").unwrap_or_default());
            let envelope = ContentLifecycleError::InvalidResponse { response: display }.envelope();
            refuse(state.hooks.as_ref(), caller, &failure_data, envelope).await
        }
        Err(open_error) => {
            let envelope = match open_error {
                OpenFailure::Status(status) => status_error_envelope(&status),
                OpenFailure::Failure(message) => ErrorEnvelope::new(500, message),
                OpenFailure::Kwargs(error) => ErrorEnvelope::new(500, error.to_string()),
            };
            refuse(state.hooks.as_ref(), caller, &failure_data, envelope).await
        }
    }
}

fn buffered_answered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &JsonObject,
    reply: BufferedReply,
) -> Response {
    // update_request_status is enqueued before response.response is validated
    state
        .hooks
        .success_status(text(data, "litellm_call_id").unwrap_or_default());
    buffered_response(reply)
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
