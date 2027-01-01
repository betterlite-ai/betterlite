use std::collections::BTreeMap;

use betterlite_azure::azure_urls::{
    AuthParams, EnvironmentHeadersRequest, resolve_auth_environment, validate_azure_environment,
};
use betterlite_config::sections::azure_credentials::{DEFAULT_SCOPE, DeploymentSettings};
use betterlite_core::api::responses_write_http::config::{
    OpenAiResponsesConfig, ResponsesConfig as _, WriteParams,
};
use betterlite_core::api::responses_ws_native::request::{
    build_litellm_metadata_for_ws, routed_first_frame,
};
use betterlite_error::error::ErrorClass;
use betterlite_foundry::chat::sources::NoSources;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_shapes::websocket::WsRequestDefaults;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use http::{HeaderName, HeaderValue, header};
use secrecy::{ExposeSecret as _, SecretString};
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

pub(crate) fn prepare(
    state: &ServerState,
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
    let defaults = request_defaults(args)?;
    let headers = validate(state, row, args, provider)?;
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

fn validate(
    state: &ServerState,
    row: &ChatDeployment,
    args: &RequestMap,
    provider: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>, ErrorClass> {
    let mut validated = if provider == "azure" {
        azure_headers(state, row, args)?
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

fn azure_headers(
    state: &ServerState,
    row: &ChatDeployment,
    args: &RequestMap,
) -> Result<BTreeMap<String, String>, ErrorClass> {
    let environment = &state.shared.environment;
    let params = AuthParams {
        tenant_id: text(args, "tenant_id").map(str::to_owned),
        client_id: text(args, "client_id").map(str::to_owned),
        client_secret: text(args, "client_secret").map(SecretString::from),
        azure_scope: text(args, "azure_scope").map(str::to_owned),
        azure_username: text(args, "azure_username").map(str::to_owned),
        azure_password: text(args, "azure_password").map(SecretString::from),
    };
    let auth = resolve_auth_environment(params, environment);
    let credentials = DeploymentSettings {
        azure_ad_token: text(args, "azure_ad_token")
            .filter(|token| !token.is_empty())
            .or_else(|| environment.get("AZURE_AD_TOKEN").map(String::as_str))
            .map(SecretString::from),
        tenant_id: auth.tenant_id,
        client_id: auth.client_id,
        client_secret: auth.client_secret,
        azure_scope: auth.azure_scope.unwrap_or_else(|| DEFAULT_SCOPE.to_owned()),
        azure_username: auth.azure_username,
        azure_password: auth.azure_password,
    };
    validate_azure_environment(EnvironmentHeadersRequest {
        headers: BTreeMap::new(),
        api_key: row.api_key.as_ref(),
        credentials: &credentials,
        refresh_enabled: state
            .config
            .sections
            .azure_credentials
            .enable_azure_ad_token_refresh,
        provider: None,
        sources: &NoSources,
    })
    .map_err(|error| plain_error(&error.to_string()))
}
