use std::collections::BTreeMap;

use crate::api::ocr_wiring::azure::Sources;
use crate::app::inference::google_sdk_call::converted;
use betterlite_azure::azure_client_secret::SecretSnapshot;
use betterlite_azure::azure_urls::{EnvironmentHeadersRequest, validate_azure_environment};
use betterlite_core::api::responses_write_http::config::{
    OpenAiResponsesConfig, ResponsesConfig as _, WriteParams,
};
use betterlite_core::api::responses_ws_native::request::{
    build_litellm_metadata_for_ws, routed_first_frame,
};
use betterlite_error::error::ErrorClass;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_shapes::websocket::WsRequestDefaults;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use http::{HeaderName, HeaderValue, header};
use secrecy::ExposeSecret as _;
use std::sync::Arc;
use url::Url;

use super::super::transport::{request_defaults, target_url};
use crate::state::ServerState;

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
    let first = routed_first_frame(source, input);
    let mut metadata =
        build_litellm_metadata_for_ws(args).map_err(|error| plain_error(&error.to_string()))?;
    if let Some(Json::Object(info)) = args.get("model_info") {
        metadata.insert("model_info".to_owned(), Json::Object(info.clone()));
    }
    let defaults = request_defaults(
        args,
        state
            .config
            .sections
            .response_chat_request
            .reasoning_auto_summary,
    )?;
    let headers = validate(state, row, args, provider).await?;
    let url = target_url(row, &name, provider)?;
    let data = RequestMap::from([("litellm_metadata".to_owned(), Json::Object(metadata))]);
    Ok(Plan {
        provider,
        name,
        url,
        headers,
        first,
        defaults,
        data,
    })
}

async fn validate(
    state: &Arc<ServerState>,
    row: &ChatDeployment,
    args: &RequestMap,
    provider: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>, ErrorClass> {
    let mut validated = if provider == "azure" {
        azure_headers(state, row, args).await?
    } else {
        let config = OpenAiResponsesConfig::new(
            &state.config.sections.openai_credentials,
            LiteLlmGlobals::default(),
            None,
            None,
        );
        config.validate_environment(
            BTreeMap::new(),
            &WriteParams {
                api_key: row.api_key.clone(),
                api_base: Some(row.api_base.clone()),
                ssl_verify: None,
            },
        )
    };
    if let Some(secret) = row
        .api_key
        .as_ref()
        .filter(|value| !value.expose_secret().is_empty())
    {
        validated.insert(
            "Authorization".to_owned(),
            format!("Bearer {}", secret.expose_secret()),
        );
    }
    validated
        .into_iter()
        .map(|(key, value)| {
            let field = HeaderName::from_bytes(key.as_bytes())
                .map_err(|error| plain_error(&error.to_string()))?;
            let mut content =
                HeaderValue::from_str(&value).map_err(|error| plain_error(&error.to_string()))?;
            content.set_sensitive(field != header::CONTENT_TYPE);
            Ok((field, content))
        })
        .collect()
}

async fn azure_headers(
    state: &Arc<ServerState>,
    row: &ChatDeployment,
    args: &RequestMap,
) -> Result<BTreeMap<String, String>, ErrorClass> {
    let sections = &state.config.sections;
    let settings = &sections.resource_sdk_settings;
    let live = &state.shared.live_secrets;
    let keys = [&row.api_key, &settings.api_key, &settings.azure_key];
    let mut candidates = keys.into_iter().flatten();
    let key = candidates.find(|value| !value.expose_secret().is_empty());
    let resolved = if let Some(value) = key {
        Some(value.clone())
    } else {
        live.first_str(&["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"])
            .await
            .map_err(|error| plain_error(&error.to_string()))?
    };
    let mut sources = Sources {
        server: Arc::clone(state),
        environment: live.environment.lock().await.clone(),
        values: SecretSnapshot::default(),
    };
    let credentials = EntraParams::from_mapping(Some(&converted(args)?))
        .map_err(|error| plain_error(&error.to_string()))?
        .deployment_settings(&sources.environment);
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
        .map_err(|error| plain_error(&error.to_string()))
}
