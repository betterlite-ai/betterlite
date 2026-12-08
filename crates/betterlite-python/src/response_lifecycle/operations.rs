use betterlite_core::api::responses_compact_call::call::CompactResponsesCall;
use betterlite_core::api::responses_compact_call::deps::{
    CompactConfigFactory, CompactResponsesDeps,
};
use betterlite_core::api::responses_compact_call::error::CompactResponsesError;
use betterlite_core::api::responses_compact_call::{acompact_responses, compact_responses};
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_call::input::ReadIdentity;
use betterlite_core::api::responses_lifecycle_call::service::LifecycleLog;
use betterlite_core::api::responses_lifecycle_write::service::ResponsesLifecycleWrite;
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_core::api::responses_provider_selection::resolution::resolve_model_provider;
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::service::WriteDeps;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::{ReplyBody, ResponsesReply};
use betterlite_openai::response_resources::response::TypedReply;

use super::convert::{self, LaxAnswer, ResponseAnswer};
use super::error::Failure;
use super::session::LifecycleCore;

const CALL_TYPE: &str = "responses";

// get_responses: the sync entry decodes, rewrites and answers the typed reply.
pub(crate) async fn get_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::read_retrieve(text)?;
    let provider = provider_of(&call.identity);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let service = core.read_service()?;
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    let reply = service
        .get_responses(&call, log)
        .await
        .map_err(|failure| read_failure(failure, &provider))?;
    read_answer(&reply, &provider)
}

// aget_responses: the async twin decodes again, then rewrites once more, over the same sync body.
pub(crate) async fn aget_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::read_retrieve(text)?;
    let provider = provider_of(&call.identity);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let service = core.read_service()?;
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    let reply = service
        .aget_responses(&call, log)
        .await
        .map_err(|failure| read_failure(failure, &provider))?;
    read_answer(&reply, &provider)
}

// list_input_items: the provider's own JSON, with no id rewrite touching it.
pub(crate) async fn list_input_items(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::read_input_items(text)?;
    let provider = provider_of(&call.identity);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let service = core.read_service()?;
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    let page = service
        .list_input_items(&call, log)
        .await
        .map_err(|failure| read_failure(failure, &provider))?;
    serde_json::to_string(&page).map_err(|source| Failure::Encode { source })
}

// alist_input_items: the async twin decodes the id before the same list runs.
pub(crate) async fn alist_input_items(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::read_input_items(text)?;
    let provider = provider_of(&call.identity);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let service = core.read_service()?;
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    let page = service
        .alist_input_items(call, log)
        .await
        .map_err(|failure| read_failure(failure, &provider))?;
    serde_json::to_string(&page).map_err(|source| Failure::Encode { source })
}

// delete_responses: the deletion record LiteLLM answers, not a response body.
pub(crate) async fn delete_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::write_call(text)?;
    let config = core.write_config();
    let service = write_service(core, &config);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let record = service.delete_responses(&call, &mut logging, &env).await?;
    serde_json::to_string(&record).map_err(|source| Failure::Encode { source })
}

// adelete_responses: the async twin decodes first and awaits the same sync entry once.
pub(crate) async fn adelete_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::write_call(text)?;
    let config = core.write_config();
    let service = write_service(core, &config);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let record = service.adelete_responses(&call, &mut logging, &env).await?;
    serde_json::to_string(&record).map_err(|source| Failure::Encode { source })
}

// cancel_responses: the cancelled response, with the same hidden provider stamp the get entry carries.
pub(crate) async fn cancel_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::write_call(text)?;
    let provider =
        convert::decoded_provider(&call.response_id, call.custom_llm_provider.as_deref());
    let config = core.write_config();
    let service = write_service(core, &config);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let reply = service.cancel_responses(&call, &mut logging, &env).await?;
    read_answer(&reply, &provider)
}

// acancel_responses: the async twin decodes first and awaits the same sync entry once.
pub(crate) async fn acancel_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::write_call(text)?;
    let provider =
        convert::decoded_provider(&call.response_id, call.custom_llm_provider.as_deref());
    let config = core.write_config();
    let service = write_service(core, &config);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    let reply = service.acancel_responses(&call, &mut logging, &env).await?;
    read_answer(&reply, &provider)
}

// compact_responses: resolve, filter options, log, restore ids, POST, then encode the reply.
pub(crate) async fn compact_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::compact_call(text)?;
    let (model, provider) = compact_target(core, &call);
    let deps = compact_deps(core);
    let mut logging = core.logging(Some(&model), CALL_TYPE)?;
    let env = core.pre_post();
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let reply = compact_responses(&deps, &call, &mut log)
        .await
        .map_err(|error| compact_failure(error, &provider, &model))?;
    compact_answer(&reply, &provider)
}

// acompact_responses: the async wrapper detects the provider without a base, forces the marker and rewrites the id again.
pub(crate) async fn acompact_response(core: &LifecycleCore, text: &str) -> Result<String, Failure> {
    let call = convert::compact_call(text)?;
    let (model, provider) = compact_target(core, &call);
    let deps = compact_deps(core);
    let mut logging = core.logging(Some(&model), CALL_TYPE)?;
    let env = core.pre_post();
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let reply = acompact_responses(&deps, &call, &mut log)
        .await
        .map_err(|error| compact_failure(error, &provider, &model))?;
    compact_answer(&reply, &provider)
}

fn provider_of(identity: &ReadIdentity) -> String {
    convert::decoded_provider(
        &identity.response_id,
        identity.custom_llm_provider.as_deref(),
    )
}

fn read_failure(failure: Box<LifecycleFailure>, provider: &str) -> Failure {
    Failure::Read {
        failure,
        provider: provider.to_owned(),
    }
}

fn read_answer(reply: &TypedReply, provider: &str) -> Result<String, Failure> {
    serde_json::to_string(&ResponseAnswer {
        response: &reply.response,
        hidden_params: convert::hidden_params(provider),
    })
    .map_err(|source| Failure::Encode { source })
}

fn write_service<'core>(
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

fn compact_deps(core: &LifecycleCore) -> CompactResponsesDeps<'_, LifecycleCore, LifecycleCore> {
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
fn compact_target(core: &LifecycleCore, call: &CompactResponsesCall) -> (String, String) {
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

fn compact_failure(error: CompactResponsesError, provider: &str, model: &str) -> Failure {
    Failure::Compact {
        error,
        provider: provider.to_owned(),
        model: model.to_owned(),
    }
}

fn compact_answer(reply: &ResponsesReply, provider: &str) -> Result<String, Failure> {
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
