use super::super::transport::{request_defaults, target_url};
use crate::api::ocr_wiring::azure::Sources;
use crate::api::realtime_websocket_route::attempt::resolution_error;
use crate::app::inference::default_keys::managed_environment::ManagedEnvironment;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::{router_calls, websocket_executors::provider_error};
use crate::state::ServerState;
use betterlite_azure::azure_client_secret::SecretSnapshot;
use betterlite_azure::azure_urls::{EnvironmentHeadersRequest, validate_azure_environment};
use betterlite_core::api::responses_write_http::config::{
    OpenAiResponsesConfig as OpenAi, ResponsesConfig as _, WriteParams,
};
use betterlite_core::api::responses_ws_native::request::{
    build_litellm_metadata_for_ws, routed_first_frame,
};
use betterlite_error::error::ErrorClass;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::api::responses_shapes::websocket::WsRequestDefaults;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::{LiteLlmGlobals as Globals, infer_openai_data_residency};
use betterlite_provider::regional_host_dispatch::context::first_secret;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::{call_setup::RequestMap, call_wrapper::error::plain_error};
use http::{HeaderName, HeaderValue, header};
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::atomic::AtomicBool;
use std::{collections::BTreeMap, sync::Arc};
use tokio::runtime::Handle;
use url::Url;
pub(crate) struct Plan {
    pub(crate) provider: &'static str,
    pub(crate) name: String,
    pub(crate) url: Url,
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    pub(crate) first: String,
    pub(crate) defaults: Option<WsRequestDefaults<Json>>,
    pub(crate) data: RequestMap,
}
pub(crate) async fn prepare(
    state: &Arc<ServerState>,
    row: &ChatDeployment,
    args: &RequestMap,
    provider: &'static str,
    name: String,
) -> Result<Plan, ErrorClass> {
    let source = text(args, "first_message").unwrap_or_default();
    let input = args.get("input").filter(|item| !matches!(item, Json::Null));
    let mut metadata =
        build_litellm_metadata_for_ws(args).map_err(|error| plain_error(&error.to_string()))?;
    if let Some(Json::Object(info)) = args.get("model_info") {
        metadata.insert("model_info".to_owned(), Json::Object(info.clone()));
    }
    let sections = &state.config.sections;
    // The transport row already includes startup environment defaults, which do not set residency.
    let dynamic = provider_defaults(state, row, args).await?;
    let sdk = &sections.resource_sdk_settings;
    let base = dynamic.api_base.as_deref().or(sdk.api_base.as_deref());
    let residency = infer_openai_data_residency(Some(provider), base);
    let data = RequestMap::from([
        ("litellm_metadata".to_owned(), Json::Object(metadata)),
        ("data_residency".to_owned(), converted(residency)?),
    ]);
    let provider_key = dynamic.api_key.as_ref();
    let keys = [provider_key, sdk.api_key.as_ref(), sdk.openai_key.as_ref()];
    let key = resolve_key(state, keys, &["OPENAI_API_KEY"]).await?;
    Ok(Plan {
        provider,
        first: routed_first_frame(source, input),
        defaults: request_defaults(args, sections.response_chat_request.reasoning_auto_summary)?,
        headers: validate(state, row, args, provider, key.as_ref()).await?,
        url: target_url(row, &name, provider)?,
        name,
        data,
    })
}
async fn provider_defaults(
    state: &Arc<ServerState>,
    row: &ChatDeployment,
    args: &RequestMap,
) -> Result<ResolvedModel, ErrorClass> {
    let server = Arc::clone(state);
    let model = text(args, "model").unwrap_or(&row.litellm_model).to_owned();
    let base = text(args, "api_base").map(str::to_owned);
    let explicit = text(args, "api_key").map(SecretString::from);
    let task = state.shared.http.tracker.spawn_blocking(move || {
        let environment = ManagedEnvironment {
            secrets: server.shared.live_secrets.clone(),
            runtime: Handle::current(),
            withheld: None,
            asked: AtomicBool::new(false),
        };
        let calls = router_calls(&server).map_err(|error| plain_error(&error.to_string()))?;
        let rows = &calls.picker.rows;
        let snapshot = rows.model_cost.load();
        let names = &server.config.model_list;
        let known = names.iter().map(|entry| entry.model_name.clone()).collect();
        let context = rows.context(&snapshot, &known, &environment);
        let request = ResolutionRequest {
            model: &model,
            custom_llm_provider: None,
            api_base: base.as_deref(),
            api_key: explicit.as_ref(),
        };
        resolve(&request, &context).map_err(|error| resolution_error(&error))
    });
    let result = task.await;
    result.map_err(|error| plain_error(&error.to_string()))?
}
async fn validate(
    state: &Arc<ServerState>,
    row: &ChatDeployment,
    args: &RequestMap,
    provider: &str,
    key: Option<&SecretString>,
) -> Result<Vec<(HeaderName, HeaderValue)>, ErrorClass> {
    let mut validated = if provider == "azure" {
        azure_headers(state, key, args).await?
    } else {
        let settings = &state.config.sections.openai_credentials;
        let config = OpenAi::new(settings, Globals::default(), None, None);
        let params = WriteParams {
            api_key: key.cloned(),
            api_base: Some(row.api_base.clone()),
            ssl_verify: None,
        };
        config.validate_environment(BTreeMap::new(), &params)
    };
    if let Some(token) = key {
        let bearer = format!("Bearer {}", token.expose_secret());
        validated.insert("Authorization".to_owned(), bearer);
    }
    validated
        .into_iter()
        .map(|(name, value)| {
            let field = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| plain_error(&error.to_string()))?;
            let mut content =
                HeaderValue::from_str(&value).map_err(|error| plain_error(&error.to_string()))?;
            content.set_sensitive(field != header::CONTENT_TYPE);
            Ok((field, content))
        })
        .collect()
}
async fn resolve_key<const N: usize>(
    state: &ServerState,
    configured: [Option<&SecretString>; N],
    names: &[&str],
) -> Result<Option<SecretString>, ErrorClass> {
    if let Some(key) = first_secret(configured) {
        return Ok(Some(key));
    }
    let result = state.shared.live_secrets.first_str(names).await;
    result.map_err(|error| plain_error(&error.to_string()))
}
async fn azure_headers(
    state: &Arc<ServerState>,
    key: Option<&SecretString>,
    args: &RequestMap,
) -> Result<BTreeMap<String, String>, ErrorClass> {
    let sections = &state.config.sections;
    let live = &state.shared.live_secrets;
    let keys = [key, sections.resource_sdk_settings.azure_key.as_ref()];
    let names = ["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"];
    let resolved = resolve_key(state, keys, &names).await?;
    let mut sources = Sources {
        server: Arc::clone(state),
        environment: live.environment.lock().await.clone(),
        values: SecretSnapshot::default(),
    };
    let mut params = EntraParams::from_mapping(Some(&converted(args)?))
        .map_err(|error| plain_error(&error.to_string()))?;
    if resolved.is_none() && params.azure_ad_token.is_none() {
        params.azure_ad_token = resolve_key(state, [], &["AZURE_AD_TOKEN"]).await?;
    }
    let credentials = params.deployment_settings(&sources.environment);
    if resolved.is_none() {
        sources.snapshot(&credentials, None).await;
    }
    let refresh_enabled = sections.azure_credentials.enable_azure_ad_token_refresh;
    let task = state.shared.http.tracker.spawn_blocking(move || {
        let injected = sources.server.azure_runtime.sources.as_deref();
        validate_azure_environment(EnvironmentHeadersRequest {
            headers: BTreeMap::new(),
            api_key: resolved.as_ref(),
            credentials: &credentials,
            refresh_enabled,
            provider: None,
            sources: injected.unwrap_or(&sources),
        })
    });
    task.await
        .map_err(|error| plain_error(&error.to_string()))?
        .map_err(|error| provider_error(&error.to_string(), error.status()))
}
