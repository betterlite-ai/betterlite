use betterlite_models::decisions::Json;
use betterlite_openai::chat::{MessageContent, Role};
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::llm_classifier::outcome::ClassifierOutcome;

use super::router::{RecordedCall, RouterRequest};
use super::{CallOut, Outcome};
use crate::router_probes::error::OperationError;

// the classification as the case reads it: a tier, a six-decimal score and cost, and its cause
pub(super) fn outcome_of(outcome: &ClassifierOutcome) -> Outcome {
    match outcome {
        ClassifierOutcome::Classified(classification) => Outcome {
            tier: Some(classification.tier.name().to_owned()),
            score: classification.score.map(|score| format!("{score:.6}")),
            signals: classification.signals.clone(),
            cause: Some(classification.cause),
            cost: classification
                .classifier_cost
                .map(|cost| format!("{cost:.6}")),
            cancelled: false,
        },
        ClassifierOutcome::DefaultModelFallback { signal } => Outcome {
            tier: None,
            score: None,
            signals: signal.iter().cloned().collect(),
            cause: Some(RoutingDecisionCause::DefaultModelFallback),
            cost: None,
            cancelled: false,
        },
    }
}

// the one router call and the facts every case about it asserts, read from the keywords it sent
pub(super) fn call_out(call: &RecordedCall) -> Result<CallOut, OperationError> {
    let (request, router) = call.read()?;
    let parts = user_parts(&request);
    Ok(CallOut {
        model: request.model,
        origin: string_field(&request.metadata, "internal_call_origin"),
        session_id: request.litellm_session_id,
        logging_off: request.turn_off_message_logging,
        masked: masked(&request.proxy_server_request),
        user_parts: parts,
        router,
    })
}

fn string_field(kwargs: &RequestKwargs, key: &str) -> Option<String> {
    let Some(Json::Text(text)) = kwargs.get(key) else {
        return None;
    };
    Some(text.clone())
}

// the parent body the classifier call carries, with its credential-named values already replaced
fn masked(request: &Json) -> Json {
    let Json::Object(fields) = request else {
        return Json::Null;
    };
    fields
        .get("originating_request_masked")
        .cloned()
        .unwrap_or(Json::Null)
}

// the part kinds the classifier model receives, mirroring the image case that must reach it
fn user_parts(request: &RouterRequest) -> Vec<String> {
    if !request.input.is_empty() {
        return native_parts(&request.input);
    }
    let Some(user) = request
        .messages
        .iter()
        .find(|message| message.role == Role::User)
    else {
        return Vec::new();
    };
    match user.content.as_ref() {
        Some(MessageContent::Text(_)) => vec!["text".to_owned()],
        Some(MessageContent::Parts(parts)) => parts.iter().map(|part| part.kind.clone()).collect(),
        None => Vec::new(),
    }
}

// the Responses call's last input item is the delegated task, whose parts reach the model
fn native_parts(input: &[Json]) -> Vec<String> {
    let Some(Json::Object(task)) = input.last() else {
        return Vec::new();
    };
    let Some(Json::List(parts)) = task.get("content") else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|part| match part {
            Json::Object(fields) => match fields.get("type") {
                Some(Json::Text(kind)) => Some(kind.clone()),
                None
                | Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
                ) => None,
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        })
        .collect()
}
