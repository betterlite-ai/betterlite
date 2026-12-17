use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::ParkedAssembled;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use indexmap::IndexMap;

use super::arming::ChatCompletion;
use super::logged_success;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{GuardrailCallback, GuardrailEvent, ProxyCallback};

struct Walk<'walk> {
    stream_gated: &'walk BTreeSet<String>,
    key: &'walk UserAPIKeyAuth,
    logging: &'walk Mutex<LoggingState>,
}

// LiteLLM's _run_deferred_stream_guardrails: audit only, since the client already holds the content
pub async fn run_deferred_stream_guardrails(
    completion: ChatCompletion,
    assembled: ParkedAssembled,
) {
    let ParkedAssembled {
        response,
        cache_hit,
    } = assembled;
    let guarded = guarded_response(&completion, response).await;
    completion
        .tasks
        .spawn(logged_success(&completion.success, guarded, cache_hit));
}

// Whatever fails here, the response as far as it got still reaches the success handlers
async fn guarded_response(completion: &ChatCompletion, response: Json) -> Json {
    let loaded = completion.guardrails.load().await;
    let captured = completion.request_data.current();
    let key_fields: UserApiKey = match convert(completion.key.as_ref()) {
        Ok(fields) => fields,
        Err(error) => {
            tracing::error!("Error in deferred streaming guardrail initialization: {error}");
            return response;
        }
    };
    let mut merged = captured.clone();
    loaded.pipelines.merge_model_level_guardrails(&mut merged);
    let streamable = loaded
        .pipelines
        .streamable_post_call_pipelines(&captured, &key_fields);
    let stream_gated = loaded.pipelines.gated_names(&streamable);
    let mut guardrail_data: JsonMap = match convert(&merged) {
        Ok(data) => data,
        Err(error) => {
            tracing::error!("Error in deferred streaming guardrail initialization: {error}");
            return response;
        }
    };
    let walk = Walk {
        stream_gated: &stream_gated,
        key: completion.key.as_ref(),
        logging: completion.logging.as_ref(),
    };
    walk_callbacks(&loaded.callbacks, &walk, &mut guardrail_data, response).await
}

// The hooks read and edit one copy of the merged request data, as LiteLLM's loop shares guardrail_data
async fn walk_callbacks(
    callbacks: &[Arc<dyn ProxyCallback>],
    walk: &Walk<'_>,
    guardrail_data: &mut JsonMap,
    response: Json,
) -> Json {
    let mut current = response;
    for callback in callbacks {
        let runs = match runs_post_call(callback.as_ref(), walk.stream_gated, guardrail_data) {
            Ok(selected) => selected,
            Err(error) => {
                tracing::error!("Error in deferred streaming guardrail initialization: {error}");
                return current;
            }
        };
        if !runs {
            continue;
        }
        match post_call_success(callback.as_ref(), guardrail_data, walk.key, &current).await {
            Ok(Some(replacement)) => current = replacement,
            Ok(None) => {}
            Err(error) => hook_failed(callback.as_ref(), &error, walk.logging),
        }
    }
    current
}

// The skips before a hook runs: not a guardrail, gated by a streamed pipeline, not selected, or already run in the stream
fn runs_post_call(
    callback: &dyn ProxyCallback,
    stream_gated: &BTreeSet<String>,
    guardrail_data: &JsonMap,
) -> Result<bool, GuardrailGateError> {
    let Some(guardrail) = callback.guardrail() else {
        return Ok(false);
    };
    if guardrail
        .guardrail_name()
        .is_some_and(|name| stream_gated.contains(name))
    {
        return Ok(false);
    }
    if !guardrail.should_run_guardrail(guardrail_data, GuardrailEvent::PostCall)? {
        return Ok(false);
    }
    let overrides = callback.overrides();
    let unified = overrides.apply_guardrail && !callback.use_native_lifecycle_hooks();
    Ok(!unified && !overrides.streaming.iterator)
}

async fn post_call_success(
    callback: &dyn ProxyCallback,
    guardrail_data: &mut JsonMap,
    key: &UserAPIKeyAuth,
    response: &Json,
) -> Result<Option<Json>, ProxyHookError> {
    let value: JsonValue = convert(response)?;
    let replaced = callback
        .post_call_success(guardrail_data, Some(key), value)
        .await?;
    replaced.as_ref().map(convert).transpose()
}

// A guardrail's HTTPException is a block, which the spend log reports as metadata.guardrail_blocked
fn hook_failed(
    callback: &dyn ProxyCallback,
    error: &ProxyHookError,
    logging: &Mutex<LoggingState>,
) {
    let name = callback
        .guardrail()
        .and_then(GuardrailCallback::guardrail_name)
        .unwrap_or("None");
    tracing::error!("Error running post-call guardrail {name} on streaming response: {error}");
    match error {
        ProxyHookError::Http { .. } => mark_blocked(logging),
        ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => {}
    }
}

fn mark_blocked(logging: &Mutex<LoggingState>) {
    let mut state = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let metadata = state
        .model_call_details
        .entry("metadata".to_owned())
        .or_insert(Json::Null);
    if *metadata == Json::Null {
        *metadata = Json::Object(IndexMap::new());
    }
    let Json::Object(fields) = metadata else {
        drop(state);
        tracing::error!(
            "the guardrail block was not recorded: model_call_details.metadata is not an object"
        );
        return;
    };
    fields.insert("guardrail_blocked".to_owned(), Json::Bool(true));
    drop(state);
}
