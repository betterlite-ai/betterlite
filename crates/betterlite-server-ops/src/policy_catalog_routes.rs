pub mod catalog;
pub mod sdk;
mod tests;

use self::catalog::{
    CATALOG_DEADLINE, POLICY_TEMPLATES_GITHUB_URL, PolicyCatalogFetcher, PolicyCatalogSettings,
};
use self::sdk::SdkSuggestModel;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_config::sections::request_body::Settings as BodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_policy::policy_suggester::{
    DEFAULT_MODEL, NO_MATCH_EXPLANATION, SUGGEST_TEMPERATURE, SuggesterError, build_system_prompt,
    build_user_prompt, filter_tool_arguments, suggest_tool,
};
use betterlite_policy::template_catalog::{TemplateCatalogError, TemplateRecord};
use betterlite_server_base::{
    auth_context::AuthContext,
    error_body::denial_response,
    json_body::{BodyError, decode_body},
};
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use http::StatusCode;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use thiserror::Error;
use url::ParseError;

#[derive(Debug, Deserialize)]
pub struct SuggestTemplatesRequest {
    #[serde(default)]
    pub attack_examples: Vec<String>,
    #[serde(default)]
    pub description: String,
    pub model: Option<String>,
}
pub type SuggestRequestError = BodyError;

pub fn decode_suggest_request(
    bytes: &[u8],
) -> Result<SuggestTemplatesRequest, SuggestRequestError> {
    // Serde also accepts positional arrays for structs, which FastAPI rejects.
    if bytes.trim_ascii_start().starts_with(b"[") {
        return Err(BodyError::value_error(
            &["body"],
            String::from("expected an object"),
        ));
    }
    decode_body(bytes)
}

pub struct SuggestModelRequest {
    pub model: String,
    pub system_prompt: String,
    pub user_prompt: String,
    pub tool: TemplateRecord,
    pub temperature: Decimal,
}
#[derive(Debug, PartialEq, Eq)]
pub struct SuggestModelReply {
    pub tool_arguments: Option<String>,
}
#[derive(Debug, Error)]
#[error("{message}")]
pub struct SuggestModelError {
    pub message: String,
}
pub trait PolicySuggestModel: Send + Sync + 'static {
    fn supported_params(&self, model: &str, provider: Option<&str>) -> Option<Vec<String>>;
    fn select_templates(
        &self,
        request: &SuggestModelRequest,
    ) -> impl Future<Output = Result<SuggestModelReply, SuggestModelError>> + Send;
}

struct Catalog<Model> {
    settings: PolicyCatalogSettings,
    fetcher: PolicyCatalogFetcher,
    model: Model,
}

pub fn production_routes(
    http: ProxiedClient,
    environment: BTreeMap<String, String>,
    model_cost: &Arc<CatalogStore>,
) -> Result<Router, ParseError> {
    let settings = PolicyCatalogSettings::from_env(|name| environment.get(name).cloned());
    let fetcher =
        PolicyCatalogFetcher::new(http.clone(), POLICY_TEMPLATES_GITHUB_URL, CATALOG_DEADLINE)?;
    Ok(routes(
        settings,
        fetcher,
        SdkSuggestModel::new(http, environment, model_cost),
    ))
}

pub fn routes<Model>(
    settings: PolicyCatalogSettings,
    fetcher: PolicyCatalogFetcher,
    model: Model,
) -> Router
where
    Model: PolicySuggestModel,
{
    Router::new()
        .route("/policy/templates", get(list::<Model>))
        .route("/policy/templates/suggest", post(suggest::<Model>))
        .with_state(Arc::new(Catalog {
            settings,
            fetcher,
            model,
        }))
}

#[derive(Debug, Error)]
enum RouteError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Catalog(#[from] TemplateCatalogError),
    #[error("AI policy suggestion requires tool calling; model '{0}' does not support it")]
    Unsupported(String),
    #[error(transparent)]
    Model(#[from] SuggestModelError),
    #[error(transparent)]
    Arguments(#[from] serde_json::Error),
    #[error(transparent)]
    Suggestion(#[from] SuggesterError),
    #[error(transparent)]
    Body(#[from] BodyError),
}
impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        match self {
            Self::Body(error) => error.into_response(),
            Self::Unsupported(_) => denial_response(&ProxyException {
                message: self.to_string(),
                error_type: String::from("validation_error"),
                param: Some(String::from("model")),
                code: String::from("400"),
                openai_code: None,
                headers: BTreeMap::new(),
                provider_specific_fields: BTreeMap::new(),
            }),
            Self::Catalog(_)
            | Self::Auth(_)
            | Self::Model(_)
            | Self::Arguments(_)
            | Self::Suggestion(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            }
        }
    }
}

type Answer = Result<Box<RawValue>, RouteError>;
async fn managed<Handler>(
    name: &str,
    caller: Option<Extension<AuthContext>>,
    handler: Handler,
) -> Result<Json<Box<RawValue>>, RouteError>
where
    Handler: Future<Output = Answer> + Send,
{
    let key = caller.and_then(|auth| auth.0.principal.source_key.0);
    let auth = default_management_auth(key.as_ref())?;
    let limits = ApiLimits::default();
    let settings = BodySettings::default();
    let deps = no_effect_deps(&settings, &limits, &NoEffects, &auth);
    let call = ManagementCall {
        function_name: name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper(call, deps, async move {
        handler.await.map_err(|error| {
            let (class, status) = if matches!(error, RouteError::Unsupported(_)) {
                ("ProxyException", 400)
            } else {
                ("Exception", 500)
            };
            ManagementFailure {
                exception: failure_facts(class, error.to_string(), Some(status)),
                error,
            }
        })
    })
    .await
    .map(Json)
}

async fn list<Model>(
    State(state): State<Arc<Catalog<Model>>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Box<RawValue>>, RouteError>
where
    Model: PolicySuggestModel,
{
    Box::pin(managed(
        "get_policy_templates",
        caller,
        state.fetcher.templates(state.settings),
    ))
    .await
}

async fn suggest<Model>(
    State(state): State<Arc<Catalog<Model>>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<Box<RawValue>>, RouteError>
where
    Model: PolicySuggestModel,
{
    let request = decode_suggest_request(&body)?;
    Box::pin(managed("suggest_policy_templates", caller, async move {
        let templates = (state.fetcher.local)()?;
        let model = request
            .model
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let provider = model.split_once('/').map(|(prefix, _)| prefix);
        if let Some(params) = state.model.supported_params(&model, provider)
            && !params.iter().any(|name| name == "tools")
        {
            return Err(RouteError::Unsupported(model));
        }
        let selection = SuggestModelRequest {
            model,
            system_prompt: build_system_prompt(&templates)?,
            user_prompt: build_user_prompt(&request.attack_examples, &request.description),
            tool: suggest_tool(),
            temperature: SUGGEST_TEMPERATURE,
        };
        Box::pin(select(&state.model, &selection, &templates))
            .await
            .inspect_err(|error| tracing::error!("AI policy suggestion failed: {error}"))
    }))
    .await
}

#[derive(Serialize)]
struct NoMatch {
    selected_templates: [TemplateRecord; 0],
    explanation: &'static str,
}

async fn select<Model>(
    client: &Model,
    request: &SuggestModelRequest,
    templates: &[TemplateRecord],
) -> Answer
where
    Model: PolicySuggestModel,
{
    let reply = client.select_templates(request).await?;
    let Some(arguments) = reply.tool_arguments else {
        return Ok(to_raw_value(&NoMatch {
            selected_templates: [],
            explanation: NO_MATCH_EXPLANATION,
        })?);
    };
    Ok(filter_tool_arguments(&arguments, templates)?)
}
