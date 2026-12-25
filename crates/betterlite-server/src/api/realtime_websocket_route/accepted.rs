use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::realtime_backend_transport::protocol::ClientSlot;
use betterlite_core::api::realtime_contracts::close::close_after_handshake_refusal;
use betterlite_core::api::realtime_websocket_route::session_end::release_after_session;
use betterlite_core::api::realtime_websocket_route::{
    Rejection, close_after_internal_failure, pre_call_or_cancelled, reject_session,
};
use betterlite_logging::analytics::python;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use http::StatusCode;
use indexmap::IndexMap;
use serde::Serialize;
use thiserror::Error;

use super::{Handshake, KeyReleases, RealtimeRouteDeps, SessionCall, SessionFailure, rejected};
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};

const CALL_ID_KEY: &str = "litellm_call_id";

// the data dict the endpoint builds: the resolved route model, the explicit query params and the parsed guardrail names
#[derive(Serialize)]
struct RealtimeData<'call> {
    model: &'call str,
    query_params: &'call IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guardrails: Option<Vec<String>>,
}

#[derive(Debug, Error)]
enum PreCallStop {
    #[error("the realtime pre-call data could not be built: {0}")]
    Data(#[source] serde_json::Error),
    #[error(transparent)]
    Step(Box<PreCallError>),
}

impl PreCallStop {
    // str(e) of what the pre-call raised, the text the guardrail_error event carries
    fn message(&self) -> String {
        match self {
            Self::Data(error) => error.to_string(),
            Self::Step(error) => match &error.failure {
                PreCallFailure::Proxy(exception) => exception.message.clone(),
                PreCallFailure::RateLimited(limited) => limited.message.clone(),
                PreCallFailure::Http { status, detail } => {
                    format!("{status}: {}", detail_text(*status, detail))
                }
            },
        }
    }
}

// HTTPException.__str__ writes a str detail bare, puts the status phrase in place of None and prints any other value as Python does
fn detail_text(status: u16, detail: &JsonValue) -> String {
    match detail {
        JsonValue::String(text) => text.clone(),
        JsonValue::Null => StatusCode::from_u16(status)
            .ok()
            .and_then(|code| code.canonical_reason())
            .unwrap_or_default()
            .to_owned(),
        // the formatter writes into a Vec, so its io error branch is unreachable
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            python::repr(detail).unwrap_or_default()
        }
    }
}

// after accept: the pre-call, then route_request and the awaited session, then finally's releases
pub(super) async fn accepted_session(
    deps: &RealtimeRouteDeps,
    handshake: &Handshake,
    model: String,
    client: &mut ClientSlot,
    releases: &mut KeyReleases<'_>,
) {
    let query = &handshake.query;
    let query_params = deps
        .templates
        .projection(query.model.as_deref(), query.intent.as_deref());
    let cancellation = deps.cancellation.child_token();
    let step = pre_call(deps, handshake, &model, &query_params, releases.key);
    let output = match pre_call_or_cancelled(step, &cancellation, &*releases).await {
        Ok(Ok(output)) => output,
        Ok(Err(stop)) => {
            refuse_after_pre_call(client, releases, &stop).await;
            return;
        }
        Err(cancelled) => {
            tracing::debug!(error = %cancelled, "the realtime pre-call was cancelled");
            return;
        }
    };
    releases.call_id =
        Some(call_id_of(&output.data).unwrap_or_else(|| output.logging.litellm_call_id.clone()));
    let call = SessionCall {
        model,
        query_params,
        data: output.data,
        logging: output.logging,
        key: releases.key.clone(),
        client: client.handle.clone(),
        cancellation,
    };
    let end = deps.sessions.run(call).await;
    if let Some(failure) = end.failure {
        close_after_failure(&deps.redactor, client, failure).await;
    }
    let Ok(()) = release_after_session(&*releases, end.logged).await;
}

// the pre-call's Exception branch: guardrail_error with its text, close 1011, then both releases under the call id it stashed
async fn refuse_after_pre_call(
    client: &mut ClientSlot,
    releases: &mut KeyReleases<'_>,
    stop: &PreCallStop,
) {
    tracing::error!(error = %stop, "Realtime pre-call error");
    if let PreCallStop::Step(error) = stop {
        releases.call_id = call_id_of(&error.data);
    }
    let message = stop.message();
    let rejection = Rejection::PreCall { message: &message };
    rejected(reject_session(client, &*releases, rejection).await);
}

// common_processing_pre_call_logic with route_type _arealtime over the synthetic request
async fn pre_call(
    deps: &RealtimeRouteDeps,
    handshake: &Handshake,
    model: &str,
    query_params: &IndexMap<String, String>,
    key: &UserAPIKeyAuth,
) -> Result<PreCallOutput, PreCallStop> {
    let body = RealtimeData {
        model,
        query_params,
        guardrails: handshake.query.guardrail_names(),
    };
    let text = serde_json::to_string(&body).map_err(PreCallStop::Data)?;
    let data = serde_json::from_str::<JsonMap>(&text).map_err(PreCallStop::Data)?;
    deps.pre_call
        .pre_call(PreCallInput {
            data,
            request: &handshake.request,
            key,
            route_type: RouteType::Realtime,
            version: None,
            model: Some(model),
            skip_guardrails: false,
        })
        .await
        .map_err(|error| PreCallStop::Step(Box::new(error)))
}

// the id the pre-call stashed the parallel slot under, which the disconnect release looks up
fn call_id_of(data: &JsonMap) -> Option<String> {
    data.get(CALL_ID_KEY)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

// the except branches: a refused handshake maps its status, anything else is redacted, sent as server_error and closed 1011
async fn close_after_failure(
    redactor: &Redactor,
    client: &mut ClientSlot,
    failure: SessionFailure,
) {
    match failure {
        SessionFailure::HandshakeRefused { status_code } => {
            tracing::error!(status_code, "Invalid status code");
            if let Err(error) = close_after_handshake_refusal(client, status_code).await {
                tracing::debug!(%error, "Could not close realtime client websocket; it is already gone");
            }
        }
        SessionFailure::Internal { message } => {
            let redacted = redactor.redact_string(&message);
            tracing::error!(error = %redacted, "Internal server error");
            close_after_internal_failure(client, &redacted).await;
        }
    }
}
