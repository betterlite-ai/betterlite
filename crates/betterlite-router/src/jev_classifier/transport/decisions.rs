use betterlite_core::api::decisions_send::clients::{
    DecisionsAsyncTransport, DecisionsSyncTransport,
};
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_core::decisions::{DecisionsArgs, DecisionsDeps, DecisionsEntryError, adecisions};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::systemone::DecisionsResponse;

use super::{JevDispatch, JevTransportError};

// RouterJevClassifierClient.evaluate through B3515's adecisions, with the router's per-request deps
pub async fn dispatch_decisions<Clients>(
    deps: DecisionsDeps<'_, Clients>,
    dispatch: &JevDispatch,
) -> Result<DecisionsResponse, JevTransportError>
where
    Clients: DecisionsSyncTransport + DecisionsAsyncTransport,
{
    let args = decisions_args(dispatch)?;
    match adecisions(deps, args).await {
        Ok(DecisionsOutput::SystemOne(response)) => Ok(response),
        Ok(DecisionsOutput::OpenAi(_)) => Err(JevTransportError::Unsupported {
            kind: "openai decisions",
        }),
        Err(error) => Err(entry_error(&error)),
    }
}

// the keyword arguments RouterJevClassifierClient passes to the router's adecisions call
pub(super) fn decisions_args(dispatch: &JevDispatch) -> Result<DecisionsArgs, JevTransportError> {
    let encoded_questions = serde_json::to_value(&dispatch.questions).map_err(unserializable)?;
    let questions = serde_json::from_value(encoded_questions).map_err(unserializable)?;
    let mut kwargs = dispatch.metadata.clone();
    kwargs.insert("state".to_owned(), Json::Text(dispatch.state.clone()));
    kwargs.insert(
        "proxy_server_request".to_owned(),
        dispatch.proxy_server_request.clone(),
    );
    kwargs.insert(
        "turn_off_message_logging".to_owned(),
        dispatch
            .turn_off_message_logging
            .map_or(Json::Null, Json::Bool),
    );
    for (key, value) in &dispatch.session {
        kwargs.insert(key.clone(), value.clone());
    }
    Ok(DecisionsArgs {
        model: dispatch.model.clone(),
        input: None,
        questions: Some(questions),
        safety_identifier: None,
        api_key: None,
        api_base: None,
        timeout: Some(dispatch.timeout),
        custom_llm_provider: None,
        extra_headers: None,
        kwargs,
    })
}

fn unserializable(_error: serde_json::Error) -> JevTransportError {
    JevTransportError::Failed {
        message: "the Jev questions cannot be serialized".to_owned(),
    }
}

pub(super) fn entry_error(error: &DecisionsEntryError) -> JevTransportError {
    if matches!(error.class(), ErrorClass::Timeout(_)) {
        return JevTransportError::Timeout;
    }
    JevTransportError::Failed {
        message: error.to_string(),
    }
}
