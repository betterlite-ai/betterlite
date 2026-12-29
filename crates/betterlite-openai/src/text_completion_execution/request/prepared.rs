use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use serde_json::Value;

use super::super::catalog::CompletionCatalog;
use super::super::failure::{CompletionFailure, PreparationError};
use super::super::http::headers::Headers;
use super::{INVALID_TYPE, Parameters, parameters, prepare};
use crate::chat::deployment::ChatDeployment;
use crate::openai_base_config::{CatalogCapabilities, Object};
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_transport::call::TextCompletionRequest;

pub struct PreparedText {
    pub request: TextCompletionRequest,
    pub headers: Headers,
}

impl PreparedText {
    pub fn from_chat(mut request: TextCompletionRequest) -> Result<Self, CompletionFailure> {
        let fields = request
            .optional_params
            .remove("extra_headers")
            .unwrap_or(Value::Null);
        let headers = serde_json::from_value::<Option<Headers>>(fields)
            .map_err(|_source| {
                CompletionFailure::new(400, INVALID_TYPE, "invalid extra_headers".to_owned())
            })?
            .unwrap_or_default();
        Ok(Self { request, headers })
    }
}

#[derive(Debug, Default, Clone)]
pub struct PreparedOptions {
    pub params: Object,
    pub headers: Headers,
}

pub(in crate::text_completion_execution) async fn provider_options(
    deployment: &ChatDeployment,
    request: &CompletionRequest,
    streamed: bool,
    (model, provider): (&str, ProviderId),
    (catalog, sets): (&ModelCatalog, &CompletionCatalog),
) -> Result<PreparedOptions, PreparationError> {
    let params = parameters(request, deployment, streamed)?;
    let fields = &request.passthrough;
    let info = fields
        .get("model_info")
        .and_then(|info| info.get("base_model"));
    let hint = fields
        .get("base_model")
        .and_then(Value::as_str)
        .or_else(|| info.and_then(Value::as_str));
    let preparation = Parameters {
        model,
        provider,
        base_model: hint.or(match &deployment.base_model {
            Some(Json::Text(name)) => Some(name.as_str()),
            Some(_) | None => None,
        }),
        supported: Vec::new(),
        capabilities: catalog,
        catalog: &CatalogCapabilities {
            chat_models: sets.chat_models.clone(),
            text_models: sets.text_models.clone(),
        },
        defaults: deployment.drop_policy.clone(),
        global_drop_params: deployment.global_drop_params,
    };
    let headers = (&request.scoped_headers, request.extra_headers.as_ref());
    prepare(preparation, params, headers).await
}
