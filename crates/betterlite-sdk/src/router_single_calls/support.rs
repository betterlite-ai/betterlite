use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::types::{Bound, BoundArgument, CallType};
use super::{
    ADAPTER_ID, CONTENT, DEPLOYMENT_ID, FILE, INPUT, METADATA, MODEL, MODEL_INFO, PROMPT, ROLE,
    SPECIFIC_DEPLOYMENT, VOICE,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::GenericOutcome;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_completion::ORIGINAL_FUNCTION;
use crate::router_completion::types::RouterError;

// A public call's prologue: the model, the call's main argument, and the attempt under original_function, on the request the fallback executor will carry.
pub(crate) fn bind_arguments(
    request: &mut RequestMap,
    model: &str,
    arguments: &[(&str, Json)],
    attempt: &str,
) {
    request.insert(String::from(MODEL), Json::Text(model.to_owned()));
    for (name, value) in arguments {
        request.insert((*name).to_owned(), value.clone());
    }
    request.insert(
        String::from(ORIGINAL_FUNCTION),
        Json::Text(attempt.to_owned()),
    );
}

// The named parameters a Python attempt signature binds out of kwargs, plus the model group and the message get_available_deployment sees for this call.
pub(crate) fn bind(call: CallType, mut request: RequestMap) -> Result<Bound, RouterError> {
    let group = match request.get(MODEL) {
        Some(Json::Text(name)) => name.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(RouterError::from("the model value must be a string"));
        }
    };
    request.shift_remove(MODEL);
    request.shift_remove(ORIGINAL_FUNCTION);
    let specific = take_specific(&mut request)?;
    let (argument, selection) = match call {
        CallType::Embedding | CallType::AEmbedding => bind_input(&mut request)?,
        CallType::ImageGeneration | CallType::AImageGeneration => {
            let prompt = take_text(&mut request, PROMPT)?;
            (BoundArgument::Prompt(prompt), user_message("prompt"))
        }
        CallType::ATextCompletion => {
            let prompt = take_text(&mut request, PROMPT)?;
            let message = user_message(&prompt);
            (BoundArgument::Prompt(prompt), message)
        }
        CallType::ATranscription => {
            let file = take_required(&mut request, FILE)?;
            (BoundArgument::File(file), user_message("prompt"))
        }
        CallType::ASpeech => {
            let input = take_text(&mut request, INPUT)?;
            let voice = request.shift_remove(VOICE).unwrap_or(Json::Null);
            (
                BoundArgument::Speech { input, voice },
                user_message("prompt"),
            )
        }
        CallType::AAdapterCompletion => {
            let adapter_id = take_text(&mut request, ADAPTER_ID)?;
            (
                BoundArgument::AdapterId(adapter_id),
                user_message("default text"),
            )
        }
        CallType::ARerank => (BoundArgument::None, Json::Null),
    };
    Ok(Bound {
        group,
        specific,
        messages: selection,
        argument,
        request,
    })
}

fn bind_input(request: &mut RequestMap) -> Result<(BoundArgument, Json), RouterError> {
    let input = match request.shift_remove(INPUT) {
        Some(input @ (Json::Text(_) | Json::List(_))) => input,
        Some(Json::Bool(_) | Json::Number(_) | Json::Object(_) | Json::Null) | None => {
            return Err(RouterError::from(
                "the input value must be a string or a list",
            ));
        }
    };
    Ok((BoundArgument::Input(input.clone()), input))
}

fn take_text(request: &mut RequestMap, field: &str) -> Result<String, RouterError> {
    match request.shift_remove(field) {
        Some(Json::Text(text)) => Ok(text),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(RouterError::from(format!(
                "the {field} value must be a string"
            )))
        }
    }
}

fn take_required(request: &mut RequestMap, field: &str) -> Result<Json, RouterError> {
    match request.shift_remove(field) {
        None | Some(Json::Null) => Err(RouterError::from(format!("the {field} value must be set"))),
        Some(given) => Ok(given),
    }
}

pub(crate) fn take_specific(request: &mut RequestMap) -> Result<Option<String>, RouterError> {
    let given = request.shift_remove(SPECIFIC_DEPLOYMENT);
    let Some(value) = given else {
        return Ok(None);
    };
    match value {
        Json::Null => Ok(None),
        Json::Text(name) => Ok(Some(name)),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => Err(
            RouterError::from("the specific_deployment value must be a string"),
        ),
    }
}

// [{"role": "user", "content": content}], the message LiteLLM hands selection or a call's prompt.
pub(crate) fn user_message(content: &str) -> Json {
    let message = JsonObject::from([
        (String::from(ROLE), Json::Text(String::from("user"))),
        (String::from(CONTENT), Json::Text(content.to_owned())),
    ]);
    Json::List(vec![Json::Object(message)])
}

// kwargs.setdefault("metadata", {}).update(defaults): absent or null starts empty, the defaults win.
pub(crate) fn merge_metadata_into(
    request: &mut RequestMap,
    defaults: &JsonObject,
) -> Result<(), RouterError> {
    let existing = request.shift_remove(METADATA);
    let mut fields = match existing {
        None | Some(Json::Null) => JsonObject::new(),
        Some(Json::Object(fields)) => fields,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(RouterError::from("the metadata value must be an object"));
        }
    };
    for (name, value) in defaults {
        fields.insert(name.clone(), value.clone());
    }
    request.insert(String::from(METADATA), Json::Object(fields));
    Ok(())
}

// _get_async_openai_model_client's dynamic key rule: a caller key the cached client doesn't hold builds its own client, and a non-object client is passed on as it came.
pub(crate) fn keep_client(potential: Json, request: &RequestMap) -> Json {
    let Some(dynamic) = request.get("api_key") else {
        return potential;
    };
    if matches!(dynamic, Json::Null) {
        return potential;
    }
    let stored = match &potential {
        Json::Object(fields) => fields.get("api_key"),
        Json::Bool(_) | Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            return potential;
        }
    };
    if stored == Some(dynamic) {
        potential
    } else {
        Json::Null
    }
}

// _stamp_retry_skip_deployment_id's input: kwargs["model_info"]["id"], when it is a non-empty string.
pub(crate) fn retry_skip_id(request: &RequestMap) -> Option<String> {
    let Some(Json::Object(model_info)) = request.get(MODEL_INFO) else {
        return None;
    };
    match model_info.get(DEPLOYMENT_ID) {
        Some(Json::Text(id)) if !id.is_empty() => Some(id.clone()),
        None
        | Some(
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_)
            | Json::Text(_),
        ) => None,
    }
}

pub(crate) fn stamp_retry_skip(error: &mut GenericError, request: &RequestMap) {
    let Some(id) = retry_skip_id(request) else {
        return;
    };
    if let GenericError::Failed(failure) = error {
        failure.retry_skip_deployment_id = Some(id);
    }
}

// A router error becomes the generic failure callers see: model_info.id from the request is the retry skip id the attempt stamped, while the router's single id is the deployment the failure names.
pub(crate) fn generic_from_router(error: RouterError, retry_skip: Option<String>) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(error.class),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: retry_skip,
    }))
}

// And back, for the router's retry loop: the skip id rides in failed_deployment_id, which B017 never overwrites, so the policy skips the deployment the request's model_info names.
pub(crate) fn router_from_generic(error: GenericError) -> RouterError {
    let failure = match error {
        GenericError::UnknownCallType(call_type) => {
            return RouterError::from(format!(
                "no executor is registered for the call type {call_type}"
            ));
        }
        GenericError::Failed(failure) => failure,
    };
    let class = match &failure.cause {
        FailureCause::Class(class) => class.clone(),
        FailureCause::Passthrough(passthrough) => plain_error(&passthrough.to_string()),
        FailureCause::Argument { key, expected } => {
            plain_error(&format!("the {key} argument is not {expected}"))
        }
    };
    let mut router = RouterError::from(class);
    router.failed_deployment_id = failure
        .retry_skip_deployment_id
        .or(failure.failed_deployment_id);
    router
}

// A router answer carries JSON, so byte, stream and http outcomes of these calls cannot cross it.
pub(crate) fn carry_json(call: &str, outcome: GenericOutcome) -> Result<Json, GenericError> {
    let form = match outcome {
        GenericOutcome::Json(body) => return Ok(body),
        GenericOutcome::Bytes(_) => "bytes",
        GenericOutcome::Stream(_) => "a stream",
        GenericOutcome::Http(_) => "an http reply",
    };
    let message = format!("the {call} call answered {form}, which a router answer cannot carry");
    Err(GenericError::from(plain_error(&message)))
}
