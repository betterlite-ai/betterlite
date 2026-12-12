use super::{Deployment, OperationError, failed};
use betterlite_config::sections::{
    Section as _, codestral_credentials, mistral_credentials, settings::JsonValue, xai_identity,
};
use betterlite_openai::xai_chat;
use std::collections::BTreeMap;
use url::Url;

pub(super) fn resolve(target: &Deployment, slug: &str) -> Result<Deployment, OperationError> {
    let mut resolved = target.clone();
    let runtime = target.self_hosted.as_deref();
    let empty = BTreeMap::new();
    let environment = runtime.map_or(&empty, |state| &state.environment);
    let (base, key) = match slug {
        "xai" => {
            let settings = xai_identity::Raw::default()
                .convert(environment)
                .map_err(|error| failed(error.to_string()))?;
            let info = xai_chat::provider_info(None, None, &settings);
            (info.api_base, info.api_key)
        }
        "codestral" => {
            let settings = codestral_credentials::Raw::default()
                .convert(environment)
                .map_err(|error| failed(error.to_string()))?;
            (settings.chat_base, settings.chat_key)
        }
        _ => {
            let settings = mistral_credentials::Raw::default()
                .convert(environment)
                .map_err(|error| failed(error.to_string()))?;
            let (base, key) = settings.resolve(
                runtime.and_then(|state| state.settings.api_base.as_deref()),
                runtime.and_then(|state| state.settings.api_key.as_ref()),
            );
            (base.to_owned(), key.cloned())
        }
    };
    if target.api_base.is_empty() {
        let url = format!("{}/chat/completions", base.trim_end_matches('/'));
        resolved.endpoint = Url::parse(&url).map_err(|error| failed(error.to_string()))?;
        resolved.api_base = base;
    }
    resolved.api_key = resolved.api_key.or(key);
    Ok(resolved)
}

use super::{
    PreparedChat, PreparedHttp, PreparedRequest, TransformRetry, XaiMistralPrepared,
    authorization_value,
};
use betterlite_openai::{
    xai_batches::transformation::get_xai_api_base, xai_identity::models_request,
};
use http::{HeaderMap, HeaderValue, Method, header::AUTHORIZATION};
use secrecy::ExposeSecret as _;

pub(super) fn models(target: &Deployment) -> Result<PreparedRequest, OperationError> {
    let settings = xai_identity::Raw::default()
        .convert(&BTreeMap::new())
        .map_err(|error| failed(error.to_string()))?;
    let base = get_xai_api_base(Some(&target.api_base), &settings);
    let plan = models_request(target.api_key.as_ref(), Some(&base), &settings)
        .map_err(|error| failed(error.to_string()))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        authorization_value(plan.authorization.expose_secret())?,
    );
    let http = PreparedHttp {
        method: Method::GET,
        url: Url::parse(&plan.url).map_err(|error| failed(error.to_string()))?,
        headers,
        body: Vec::new(),
        deadline: target.timeout,
        body_limit: None,
    };
    let chat = PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: None,
    };
    Ok(PreparedRequest::XaiMistral(XaiMistralPrepared {
        chat: Box::new(chat),
        stream: false,
        xai: true,
        search: None,
        failure: None,
    }))
}

use super::{ChatOperation, ProxiedClient, convert};
use betterlite_core::xai_mistral::oauth::Account;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Headers;
use std::borrow::Cow;

pub(super) fn headers(
    deployment: &Deployment,
    chat: &ChatOperation,
    xai: bool,
) -> Result<HeaderMap, OperationError> {
    let passthrough = &chat.request.passthrough;
    let supplied = passthrough
        .get("headers")
        .or_else(|| passthrough.get("extra_headers"));
    let options: Option<Headers> = convert(supplied)?;
    let mut headers =
        header_map(&options.unwrap_or_default()).map_err(|error| failed(error.to_string()))?;
    if let Some(key) = deployment.credential() {
        headers.insert(AUTHORIZATION, authorization_value(key.expose_secret())?);
        return Ok(headers);
    }
    if let Some(value) = headers.get_mut(AUTHORIZATION) {
        value.set_sensitive(true);
        return Ok(headers);
    }
    if !xai
        || !chat
            .request
            .passthrough
            .get("use_xai_oauth")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
    {
        return Err(OperationError::MissingApiKey);
    }
    Ok(headers)
}

pub(super) async fn sign<'call>(
    plan: &'call XaiMistralPrepared,
    deployment: &Deployment,
    client: &ProxiedClient,
) -> Result<Cow<'call, PreparedChat>, OperationError> {
    let chat = plan.chat.as_ref();
    if chat.http.headers.contains_key(AUTHORIZATION) {
        return Ok(Cow::Borrowed(chat));
    }
    let (url, credential) = oauth_target(deployment, client).await?;
    let mut outgoing = chat.clone();
    outgoing.http.url = if plan.search.is_some() {
        url.join("../responses")
            .map_err(|error| failed(error.to_string()))?
    } else {
        url
    };
    outgoing.http.headers.insert(AUTHORIZATION, credential);
    Ok(Cow::Owned(outgoing))
}

async fn oauth_target(
    deployment: &Deployment,
    client: &ProxiedClient,
) -> Result<(Url, HeaderValue), OperationError> {
    let empty = BTreeMap::new();
    let env = deployment
        .self_hosted
        .as_deref()
        .map_or(&empty, |state| &state.environment);
    let account = Account::from_env(env).map_err(|error| failed(error.to_string()))?;
    let mut tokens = account.tokens(client, deployment.timeout);
    let headers = xai_chat::validate_environment(xai_chat::Environment {
        headers: Headers::new(),
        api_key: None,
        settings: &account.identity,
        model: &deployment.model,
        use_xai_oauth: true,
        oauth: &mut tokens,
    })
    .await
    .map_err(|error| failed(error.to_string()))?;
    let credential = headers
        .get("Authorization")
        .ok_or(OperationError::MissingApiKey)?;
    let base = xai_chat::complete_url(&xai_chat::UrlInput {
        api_base: None,
        api_key: None,
        settings: &account.identity,
        use_xai_oauth: true,
        oauth: &tokens,
    });
    let url = Url::parse(&base).map_err(|error| failed(error.to_string()))?;
    Ok((url, authorization_value(credential)?))
}
