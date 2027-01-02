use std::collections::BTreeMap;
use std::error::Error;

use betterlite_core::api::interactions::create::error::InteractionCreateError;
use betterlite_core::api::interactions::get::error::InteractionGetError;
use betterlite_core::api::interactions::lifecycle::error::InteractionLifecycleError;
use betterlite_core::api::responses_create::error::CreateError;
use betterlite_core::api::responses_create_call::error::AsyncCreateCause;
use betterlite_core::api::responses_create_http::error::CreateError as HttpCreateError;
use betterlite_core::api::responses_handler::error::InteractionsHandlerError;
use betterlite_http::interactions::base::RequestFailure;
use betterlite_http::interactions::create::CreateInteractionError;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use betterlite_vertex::studio_interactions::error::StudioInteractionError;
use indexmap::IndexMap;

use crate::api::interaction_routes::calls::Failure;
use crate::api::responses_routes::provider::bridge::BridgedError;

impl Failure {
    pub(crate) fn response_headers(&self) -> Option<ResponseHeaders> {
        match self {
            Self::Get(failure) => match &failure.error {
                InteractionGetError::Transport(error) => status_headers(error),
                InteractionGetError::Provider(error) => provider_headers(error),
                InteractionGetError::Logging(_)
                | InteractionGetError::Client(_)
                | InteractionGetError::Unsupported { .. } => None,
            },
            Self::Delete(failure) => lifecycle(&failure.error),
            Self::Cancel(failure) => lifecycle(&failure.error),
            Self::Create(failure) => {
                if let InteractionCreateError::Native(native) = &failure.error {
                    native_headers(native)
                } else if let InteractionCreateError::Bridge(bridge) = &failure.error {
                    bridged_headers(bridge)
                } else {
                    None
                }
            }
            Self::Argument(_) | Self::Timeout(_) | Self::Response(_) | Self::Poll(_) => None,
        }
    }
}

fn lifecycle<Settlement>(
    failure: &InteractionLifecycleError<GoogleInteractionError, Settlement>,
) -> Option<ResponseHeaders>
where
    Settlement: Error + Send + Sync + 'static,
{
    match failure {
        InteractionLifecycleError::Transport(error) => status_headers(error),
        InteractionLifecycleError::Provider(error) => provider_headers(error),
        InteractionLifecycleError::Client(_)
        | InteractionLifecycleError::Unsupported { .. }
        | InteractionLifecycleError::Logging(_)
        | InteractionLifecycleError::Timeout { .. }
        | InteractionLifecycleError::Settlement(_) => None,
    }
}

fn native_headers(
    error: &CreateInteractionError<GoogleInteractionError>,
) -> Option<ResponseHeaders> {
    match error {
        CreateInteractionError::Provider(provider) => provider_headers(provider),
        CreateInteractionError::Transport(transport) => status_headers(transport),
        CreateInteractionError::Client(_)
        | CreateInteractionError::Parameters(_)
        | CreateInteractionError::Input(_) => None,
    }
}

fn provider_headers(error: &GoogleInteractionError) -> Option<ResponseHeaders> {
    if let GoogleInteractionError::Status { headers, .. } = error {
        return Some(copied(headers));
    }
    let GoogleInteractionError::Studio(StudioInteractionError::Gemini { headers, .. }) = error
    else {
        return None;
    };
    Some(ResponseHeaders(headers.clone()))
}

fn status_headers(error: &RequestFailure) -> Option<ResponseHeaders> {
    let RequestFailure::Status { headers, .. } = error else {
        return None;
    };
    Some(copied(headers))
}

fn copied(headers: &BTreeMap<String, String>) -> ResponseHeaders {
    let mut copy = IndexMap::new();
    for (name, value) in headers {
        copy.insert(name.clone(), value.clone());
    }
    ResponseHeaders(copy)
}

fn bridged_headers(error: &InteractionsHandlerError<BridgedError>) -> Option<ResponseHeaders> {
    let InteractionsHandlerError::Call(call) = error else {
        return None;
    };
    if let BridgedError::Generic(GenericError::Failed(failure)) = call {
        return failure.response_headers.as_deref().cloned();
    }
    let BridgedError::Create(created) = call else {
        return None;
    };
    let AsyncCreateCause::Create(CreateError::Request(HttpCreateError::Provider(provider))) =
        created.cause.as_ref()
    else {
        return None;
    };
    Some(
        provider
            .headers
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Text(text) => Some((name.clone(), text.clone())),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
    )
}
