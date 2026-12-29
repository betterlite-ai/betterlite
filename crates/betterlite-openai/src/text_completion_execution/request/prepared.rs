use super::super::{catalog::CompletionCatalog, http::headers::Headers};
use super::{
    CatalogCapabilities, ChatDeployment, CompletionFailure, CompletionRequest, Error, INVALID_TYPE,
    Json, ModelCatalog, Object, Parameters, ProviderId, TransportRequest, Value, parameters,
    prepare,
};

pub struct PreparedText {
    pub request: TransportRequest,
    pub headers: Headers,
}

impl PreparedText {
    pub fn from_chat(mut request: TransportRequest) -> Result<Self, CompletionFailure> {
        let fields = request.optional_params.remove("extra_headers");
        let message = "invalid extra_headers";
        let headers = serde_json::from_value::<Option<Headers>>(fields.unwrap_or_default())
            .map_err(|_source| CompletionFailure::new(400, INVALID_TYPE, message.to_owned()))?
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
) -> Result<PreparedOptions, Error> {
    let params = parameters(request, deployment, streamed)?;
    let fields = &request.passthrough;
    let direct = fields.get("base_model").and_then(Value::as_str);
    let preparation = Parameters {
        model,
        provider,
        base_model: direct.or_else(|| match &deployment.base_model {
            Some(Json::Text(name)) => Some(name.as_str()),
            Some(_) | None => fields.get("model_info")?.get("base_model")?.as_str(),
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
