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

use super::super::open::text;
use super::super::ports::{BufferedReply, ContentHooks, OpenCall, OpenFailure, OpenedContent};
use super::super::reply::{buffered_response, envelope_response, exception_envelope};
use super::super::state::FileContentState;
use super::stream;
use super::{Chosen, ContentRequest};
use crate::api::managed_file_routes::validate_provider_path;
use crate::api::vector_file_resolution::Caller;

const EXCEPTION_TEMPLATE: &str =
    "litellm.proxy.proxy_server.retrieve_file_content(): Exception occured - ";

pub(super) async fn buffered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: &mut JsonObject,
    request: &ContentRequest<'_>,
    chosen: &Chosen<'_, Catalog>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync,
{
    let (call_file_id, call_provider, trusted) = if chosen.outcome.use_model_routing {
        match routed_call(chosen.catalog, data, request.file_id, chosen.outcome) {
            Ok(parts) => parts,
            Err(envelope) => {
                return refuse(state.hooks.as_ref(), caller, data, envelope).await;
            }
        }
    } else {
        if text(data, "custom_llm_provider").is_none()
            && let Err(error) = validate_provider_path(request.path_provider)
        {
            let envelope = exception_envelope(&error);
            return refuse(state.hooks.as_ref(), caller, data, envelope).await;
        }
        (
            request.file_id.to_owned(),
            chosen.provider.to_owned(),
            chosen.team_credentials.clone(),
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

fn routed_call<Catalog>(
    catalog: Option<&Catalog>,
    data: &mut JsonObject,
    file_id: &str,
    outcome: &RoutingOutcome,
) -> Result<(String, String, Option<TrustedCredentials>), ErrorEnvelope>
where
    Catalog: CredentialCatalog,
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
    if let Some(secret) = catalog.and_then(|source| source.provider_secret(used, None)) {
        let snapshot = trusted.get_or_insert_default();
        snapshot.values.insert(String::from("api_key"), secret);
    }
    if let Some(original) = outcome.original_file_id.as_deref() {
        tracing::debug!(
            "Retrieved file content using model: {used}, file_id: {file_id} -> {original}"
        );
    } else {
        tracing::debug!("Retrieved file content using model: {used}");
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

pub(super) async fn open_answered<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    call: OpenCall,
    failure_data: JsonObject,
    tasks: &TaskTracker,
) -> Response
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    match state.opener.open(call).await {
        Ok(OpenedContent::Buffered(Some(reply), _display)) => {
            buffered_answered(state, &failure_data, reply)
        }
        Ok(OpenedContent::Streamed(reply)) => {
            stream::streamed_response(state, caller, failure_data, *reply, tasks)
        }
        Ok(OpenedContent::Buffered(None, display)) => {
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
    data: &JsonObject,
    reply: BufferedReply,
) -> Response {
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
