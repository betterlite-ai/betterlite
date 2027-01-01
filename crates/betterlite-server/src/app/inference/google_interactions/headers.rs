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

use super::calls::Failure;
use crate::api::responses_routes::provider::bridge::BridgedError;

impl Failure {
    // the headers the provider answered the failed call with, which the router's retry delay and the proxy's failure headers read
    pub(crate) fn response_headers(&self) -> Option<ResponseHeaders> {
        match self {
            Self::Create(failure) => match &failure.error {
                InteractionCreateError::Native(native) => native_headers(native),
                InteractionCreateError::Bridge(bridge) => bridged_headers(bridge),
                InteractionCreateError::Resolution(_)
                | InteractionCreateError::OptionalParams(_)
                | InteractionCreateError::Affinity(_)
                | InteractionCreateError::Limit(_)
                | InteractionCreateError::DuplicateArgument { .. }
                | InteractionCreateError::Client(_)
                | InteractionCreateError::LoggingMissing
                | InteractionCreateError::Logging(_)
                | InteractionCreateError::Timeout { .. }
                | InteractionCreateError::DeadlineExceeded
                | InteractionCreateError::Input(_) => None,
            },
            Self::Get(failure) => match &failure.error {
                InteractionGetError::Provider(error) => provider_headers(error),
                InteractionGetError::Transport(error) => status_headers(error),
                InteractionGetError::Unsupported { .. }
                | InteractionGetError::Logging(_)
                | InteractionGetError::Client(_) => None,
            },
            Self::Delete(failure) => lifecycle_headers(&failure.error),
            Self::Cancel(failure) => lifecycle_headers(&failure.error),
            Self::Argument(_) | Self::Timeout(_) | Self::Response(_) | Self::Poll(_) => None,
        }
    }
}

fn lifecycle_headers<Settlement>(
    error: &InteractionLifecycleError<GoogleInteractionError, Settlement>,
) -> Option<ResponseHeaders>
where
    Settlement: std::error::Error + Send + Sync + 'static,
{
    match error {
        InteractionLifecycleError::Provider(provider) => provider_headers(provider),
        InteractionLifecycleError::Transport(transport) => status_headers(transport),
        InteractionLifecycleError::Unsupported { .. }
        | InteractionLifecycleError::Logging(_)
        | InteractionLifecycleError::Client(_)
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
    match error {
        GoogleInteractionError::Status { headers, .. } => Some(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ),
        GoogleInteractionError::Studio(StudioInteractionError::Gemini { headers, .. }) => Some(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ),
        GoogleInteractionError::Studio(_)
        | GoogleInteractionError::Vertex(_)
        | GoogleInteractionError::Params { .. }
        | GoogleInteractionError::Credentials { .. }
        | GoogleInteractionError::BlockingInRuntime
        | GoogleInteractionError::Record(_)
        | GoogleInteractionError::Stream(_)
        | GoogleInteractionError::Runtime(_) => None,
    }
}

fn status_headers(error: &RequestFailure) -> Option<ResponseHeaders> {
    let RequestFailure::Status { headers, .. } = error else {
        return None;
    };
    Some(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    )
}

// the Responses call's provider failure, or the headers a router failure of the bridged call carried
fn bridged_headers(error: &InteractionsHandlerError<BridgedError>) -> Option<ResponseHeaders> {
    let InteractionsHandlerError::Call(call) = error else {
        return None;
    };
    match call {
        BridgedError::Create(created) => {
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
                        Json::Null
                        | Json::Bool(_)
                        | Json::Number(_)
                        | Json::List(_)
                        | Json::Object(_) => None,
                    })
                    .collect(),
            )
        }
        BridgedError::Generic(GenericError::Failed(failure)) => {
            failure.response_headers.as_deref().cloned()
        }
        BridgedError::Generic(GenericError::UnknownCallType(_)) => None,
        BridgedError::Resolution(_)
        | BridgedError::Logging(_)
        | BridgedError::Answer(_)
        | BridgedError::Synthetic(_)
        | BridgedError::Transport(_)
        | BridgedError::SourceDecode(_)
        | BridgedError::Decode(_)
        | BridgedError::Rewrite(_)
        | BridgedError::Event(_)
        | BridgedError::Chat => None,
    }
}
