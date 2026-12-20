use betterlite_core::api::responses_compact_call::call::CompactResponsesCall;
use betterlite_core::api::responses_compact_call::deps::CompactResponsesDeps;
use betterlite_core::api::responses_compact_call::error::CompactResponsesError;
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_call::input::ReadIdentity;
use betterlite_core::api::responses_lifecycle_write::service::ResponsesLifecycleWrite;
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_core::api::responses_provider_selection::resolution::resolve_model_provider;
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::service::WriteDeps;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::{ReplyBody, ResponsesReply};
use betterlite_openai::response_resources::response::TypedReply;

use super::convert::{self, LaxAnswer, ResponseAnswer};
use super::error::Failure;
use super::session::LifecycleCore;

pub(super) const CALL_TYPE: &str = "responses";

#[cfg_attr(test, mutants::skip)]
pub(super) fn provider_of(identity: &ReadIdentity) -> String {
    convert::decoded_provider(
        &identity.response_id,
        identity.custom_llm_provider.as_deref(),
    )
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn read_failure(failure: Box<LifecycleFailure>, provider: &str) -> Failure {
    Failure::Read {
        failure,
        provider: provider.to_owned(),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn read_answer(reply: &TypedReply, provider: &str) -> Result<String, Failure> {
    serde_json::to_string(&ResponseAnswer {
        response: &reply.response,
        hidden_params: convert::hidden_params(provider),
    })
    .map_err(|source| Failure::Encode { source })
}

#[cfg_attr(test, mutants::skip)]
pub(super) const fn write_service<'core>(
    core: &'core LifecycleCore,
    config: &'core OpenAiResponsesConfig<'core>,
) -> ResponsesLifecycleWrite<'core, OpenAiResponsesConfig<'core>, LifecycleCore> {
    ResponsesLifecycleWrite {
        deps: WriteDeps {
            config,
            source: core,
            supplied: None,
            shared_session: None,
        },
        request_timeout: core.request_timeout,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn compact_deps(
    core: &LifecycleCore,
) -> CompactResponsesDeps<'_, LifecycleCore, LifecycleCore> {
    CompactResponsesDeps {
        resolver: core,
        lookup: core,
        configs: core,
        source: core,
        environment: &core.environment,
        drop_params: core.drop_params,
    }
}

// The model and provider LiteLLM's exception_type receives for a compact failure.
#[cfg_attr(test, mutants::skip)]
pub(super) fn compact_target(
    core: &LifecycleCore,
    call: &CompactResponsesCall,
) -> (String, String) {
    if let Some(provider) = &call.custom_llm_provider {
        return (call.model.clone(), provider.clone());
    }
    let mut params = CallParams::default();
    let mut local_vars = ParameterMap::new();
    match resolve_model_provider(core, &call.model, None, &mut params, &mut local_vars) {
        Ok((model, provider)) => (model, provider),
        Err(_error) => (call.model.clone(), String::new()),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn compact_failure(
    error: CompactResponsesError,
    provider: &str,
    model: &str,
) -> Failure {
    Failure::Compact {
        error: Box::new(error),
        provider: provider.to_owned(),
        model: model.to_owned(),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn compact_answer(reply: &ResponsesReply, provider: &str) -> Result<String, Failure> {
    let hidden = convert::hidden_params(provider);
    match &reply.response {
        ReplyBody::Typed(response) => serde_json::to_string(&ResponseAnswer {
            response: response.as_ref(),
            hidden_params: hidden,
        })
        .map_err(|source| Failure::Encode { source }),
        ReplyBody::Lax(fields) => serde_json::to_string(&LaxAnswer {
            response: Json::Object(fields.clone()),
            hidden_params: hidden,
        })
        .map_err(|source| Failure::Encode { source }),
    }
}
