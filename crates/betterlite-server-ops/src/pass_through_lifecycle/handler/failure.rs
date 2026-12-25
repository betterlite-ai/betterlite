use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use indexmap::IndexMap;
use url::Url;

use super::super::request_prep::types::FailureCause;
use super::errors::{HandlerFailure, chain, is_guardrail_intervention, mapped_proxy_exception};
use super::logging::logging_view;
use super::reply::{json_map_of, request_data_of};
use super::{PassThroughHandler, PassThroughReply, ReplyBody};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ModifiedResponseError;
use betterlite_server_passthrough::passthrough::failure_payload::{
    build_failure_payload, carry_guardrail_logging_info,
};

// pass_through_request's except blocks: ModifyResponse answers 200, everything else raises.
pub(super) fn failure_reply(
    handler: &PassThroughHandler,
    failure: &HandlerFailure,
    auth: &UserAPIKeyAuth,
) -> Result<PassThroughReply, Box<ProxyException>> {
    match failure.cause.as_ref() {
        FailureCause::ModifyResponse(modified) => modified_reply(handler, modified, auth),
        FailureCause::Http(_) | FailureCause::Proxy(_) | FailureCause::Other(_) => {
            generic_failure(handler, failure, auth)
        }
    }
}

fn modified_reply(
    handler: &PassThroughHandler,
    modified: &ModifiedResponseError,
    auth: &UserAPIKeyAuth,
) -> Result<PassThroughReply, Box<ProxyException>> {
    let name = modified.guardrail_name.as_deref().unwrap_or("None");
    let preview = modified.message.chars().take(200).collect::<String>();
    tracing::info!("pass_through_endpoint: Guardrail {name} modified response: {preview}");
    let cause = FailureCause::ModifyResponse(modified.clone());
    let hook_result = handler
        .deps
        .hooks
        .post_call_failure_hook(auth, &cause, JsonMap::new(), None);
    if let Err(error) = hook_result {
        tracing::warn!(
            "pass_through_endpoint: post_call_failure_hook raised during guardrail block: {error}"
        );
    }
    let text = safe_dumps(
        &modified_error_body(modified),
        DEFAULT_MAX_RECURSE_DEPTH,
        None,
    )
    .map_err(|error| mapped_proxy_exception(&error.to_string(), 500, BTreeMap::new()))?;
    let content = Bytes::from(text.into_bytes());
    let headers = IndexMap::from([("content-type".to_owned(), "application/json".to_owned())]);
    Ok(PassThroughReply {
        status: 200,
        headers,
        body: ReplyBody::Bytes(content),
    })
}

fn generic_failure(
    handler: &PassThroughHandler,
    failure: &HandlerFailure,
    auth: &UserAPIKeyAuth,
) -> Result<PassThroughReply, Box<ProxyException>> {
    let api_base = failure.context.url.as_ref().map(Url::as_str);
    let custom = handler
        .deps
        .headers
        .custom_headers(auth, &failure.context.call_id, api_base);
    log_rejection(failure);
    let request_data = match json_map_of(&failure_request_payload(failure)) {
        Ok(data) => data,
        Err(error) => {
            return Err(mapped_proxy_exception(
                &error.to_string(),
                500,
                header_entries(&custom),
            ));
        }
    };
    let hook_result = handler.deps.hooks.post_call_failure_hook(
        auth,
        &failure.cause,
        request_data,
        Some(failure.traceback.clone()),
    );
    let headers = header_entries(&custom);
    if let Err(error) = hook_result {
        return Err(mapped_proxy_exception(
            &chain(&error).pop().unwrap_or_default(),
            500,
            headers,
        ));
    }
    match failure.cause.as_ref() {
        FailureCause::Proxy(exception) => Err(Box::new(exception.clone())),
        FailureCause::Http(error) => {
            Err(mapped_proxy_exception(&error.detail, error.status, headers))
        }
        FailureCause::Other(message) => Err(mapped_proxy_exception(message, 500, headers)),
        FailureCause::ModifyResponse(modified) => modified_reply(handler, modified, auth),
    }
}

// verbose_proxy_logger.warning / .exception for the failure, the exception log keeping LiteLLM's typo
fn log_rejection(failure: &HandlerFailure) {
    let message = match failure.cause.as_ref() {
        FailureCause::ModifyResponse(error) => error.message.clone(),
        FailureCause::Http(error) => error.detail.clone(),
        FailureCause::Proxy(error) => error.message.clone(),
        FailureCause::Other(text) => text.clone(),
    };
    if is_guardrail_intervention(&failure.cause) {
        tracing::warn!(
            "pass_through_endpoint: request blocked by guardrail - {}",
            message
        );
    } else {
        tracing::error!(
            traceback = %failure.traceback,
            "litellm.proxy.proxy_server.pass_through_endpoint(): Exception occured - {}",
            message
        );
    }
}

// _parsed_body or {}, kwargs over it, the logging object, model and provider, then the guardrail span
fn failure_request_payload(failure: &HandlerFailure) -> RequestData {
    let parsed = failure
        .context
        .body
        .as_ref()
        .and_then(|body| request_data_of(body).ok());
    let view = failure
        .context
        .logging_obj
        .as_ref()
        .map(|logging| logging_view(&logging.object));
    let mut payload = build_failure_payload(
        parsed.as_ref(),
        failure.context.kwargs.as_ref(),
        view.as_ref(),
        failure.custom_llm_provider.as_deref(),
        None,
    );
    carry_guardrail_logging_info(&mut payload, failure.guardrail_data.as_deref());
    payload
}

fn modified_error_body(modified: &ModifiedResponseError) -> Json {
    let message = if modified.message.is_empty() {
        "Response blocked by guardrail"
    } else {
        modified.message.as_str()
    };
    let guardrail_name = modified
        .guardrail_name
        .as_ref()
        .map_or(Json::Null, |name| Json::Text(name.clone()));
    let error = IndexMap::from([
        ("message".to_owned(), Json::Text(message.to_owned())),
        ("type".to_owned(), Json::Text("content_filter".to_owned())),
        ("guardrail_name".to_owned(), guardrail_name),
        ("model".to_owned(), Json::Text(modified.model.clone())),
    ]);
    Json::Object(IndexMap::from([("error".to_owned(), Json::Object(error))]))
}

fn header_entries(headers: &IndexMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}
