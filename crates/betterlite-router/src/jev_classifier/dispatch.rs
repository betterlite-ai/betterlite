use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_models::decisions::systemone::DecisionsResponse;
use betterlite_redact::structured::redact::redact_credentials_in_payload;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::classifier_verdict::call::{
    RequestKwargs, effective_logging_off, parent_session_kwargs,
};
use crate::llm_classifier::call::forwarded_metadata;
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::ClassifierRequest;

use super::transport::{JevDispatch, JevHttpCall};
use super::wire::{JevSystemOneRequest, JevSystemOneResponse, parse_verdict};

// RouterJevClassifierClient.evaluate's adecisions arguments, resolved from the parent request
pub(super) fn dispatch(
    request: &ClassifierRequest<'_>,
    body: &JevSystemOneRequest,
    deployment_name: &str,
    timeout: Duration,
) -> Result<JevDispatch, ClassifierError> {
    let metadata = forwarded_metadata(request.request_kwargs)?;
    let turn_off_message_logging = effective_logging_off(request.request_kwargs)?;
    let proxy_server_request = proxy_server_request(request.request_kwargs, body, deployment_name)?;
    Ok(JevDispatch {
        model: deployment_name.to_owned(),
        state: body.state.clone(),
        questions: body.questions.clone(),
        timeout,
        metadata,
        proxy_server_request,
        turn_off_message_logging,
        session: parent_session_kwargs(request.request_kwargs),
    })
}

// HttpJevClassifierClient.evaluate's POST: base.rstrip("/") + /v1/systemone with the bearer key
pub(super) fn http_call(
    api_base: &str,
    api_key: &SecretString,
    request: &JevSystemOneRequest,
    timeout: Duration,
) -> Result<JevHttpCall, serde_json::Error> {
    let base = api_base.trim_end_matches('/');
    let body = serde_json::to_vec(request)?;
    let authorization = SecretString::from(format!("Bearer {}", api_key.expose_secret()));
    Ok(JevHttpCall {
        url: format!("{base}/v1/systemone"),
        authorization,
        request: request.clone(),
        body,
        timeout,
    })
}

// {"originating_request_masked": ..., "body": request with the deployment name as its model}
fn proxy_server_request(
    request_kwargs: Option<&RequestKwargs>,
    body: &JevSystemOneRequest,
    deployment_name: &str,
) -> Result<Json, serde_json::Error> {
    let mut updated = body.clone();
    deployment_name.clone_into(&mut updated.model);
    let mut request_body = IndexMap::with_capacity(2);
    request_body.insert(
        "originating_request_masked".to_owned(),
        masked_originating_request(request_kwargs),
    );
    request_body.insert(
        "body".to_owned(),
        serde_json::from_value(serde_json::to_value(&updated)?)?,
    );
    Ok(Json::Object(request_body))
}

// RouterJevClassifierClient converts DecisionsResponse + hidden params into the Jev response shape
pub(super) fn deployment_verdict(response: &DecisionsResponse) -> Option<JevSystemOneResponse> {
    let mut fields = IndexMap::new();
    if let Some(model) = &response.model {
        fields.insert("model".to_owned(), Json::Text(model.clone()));
    }
    fields.insert(
        "answers".to_owned(),
        serde_json::from_value(serde_json::to_value(&response.answers).ok()?).ok()?,
    );
    if let Some(usage) = &response.usage {
        fields.insert(
            "usage".to_owned(),
            serde_json::from_value(serde_json::to_value(usage).ok()?).ok()?,
        );
    }
    for (source, target) in [
        ("response_cost", "classifier_cost"),
        ("custom_llm_provider", "classifier_provider"),
    ] {
        if let Some(value) = response.hidden_params.get(source) {
            fields.insert(target.to_owned(), value.clone());
        }
    }
    let bytes = serde_json::to_vec(&Json::Object(fields)).ok()?;
    parse_verdict(&bytes).ok()
}

// masked_originating_request: the parent body with every credential-named value replaced
fn masked_originating_request(request_kwargs: Option<&RequestKwargs>) -> Json {
    let Some(body) = request_kwargs.and_then(|kwargs| {
        let Some(Json::Object(request)) = kwargs.get("proxy_server_request") else {
            return None;
        };
        request.get("body")
    }) else {
        return Json::Null;
    };
    let Ok(serialized) = serde_json::to_value(body) else {
        return Json::Null;
    };
    let Some(fields) = serialized.as_object() else {
        return Json::Null;
    };
    serde_json::from_value(redact_credentials_in_payload(fields)).unwrap_or(Json::Null)
}
