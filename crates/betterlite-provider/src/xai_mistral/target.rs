use super::{Deployment, OperationError, OperationRequest, failed};
use crate::compatible_providers::credentials::{Link, first_set};
use crate::provider::credentials::{Passed, Purpose, Resolved};
use crate::provider::subscription::provider_error;
use betterlite_config::sections::{Section as _, mistral_credentials, xai_identity};
use betterlite_openai::chat_choices::endpoint::complete_url;
use betterlite_openai::xai_chat;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use url::Url;

const CODESTRAL_BASE: &str = "https://codestral.mistral.ai/v1";

pub(super) async fn resolve_live(
    deployment: &Deployment,
    slug: &str,
    secrets: &LiveSecrets,
) -> Result<Resolved, OperationError> {
    let passed = Passed::from(deployment);
    let (base, default_base, configured, key) = if slug == "xai" {
        let loaded = deployment
            .subscription
            .as_ref()
            .and_then(|runtime| runtime.xai_account.identity.xai_key.as_ref());
        (
            Link::Variable("XAI_API_BASE"),
            xai_chat::DEFAULT_API_BASE,
            loaded,
            Link::Variable("XAI_API_KEY"),
        )
    } else {
        (
            Link::Secret("CODESTRAL_API_BASE"),
            CODESTRAL_BASE,
            None,
            Link::Variable("CODESTRAL_API_KEY"),
        )
    };
    let api_base = if passed.api_base.is_none() {
        let chain = [base, Link::Text(Some(default_base))];
        first_set(&chain, secrets)
            .await?
            .map(|text| text.expose_secret().to_owned())
    } else {
        None
    };
    let api_key = if passed.api_key.is_none() {
        first_set(&[Link::Key(configured), key], secrets).await?
    } else {
        None
    };
    Ok(Resolved { api_key, api_base })
}

pub(super) async fn fill_live(
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    let Some((slug @ ("xai" | "codestral"), _)) = deployment.model.split_once('/') else {
        return Ok(());
    };
    let (Some(_), Some(runtime)) = (Purpose::of(request), deployment.regional.as_deref()) else {
        return Ok(());
    };
    let resolved = resolve_live(deployment, slug, &runtime.secrets).await?;
    if let Some(base) = &resolved.api_base {
        deployment.endpoint = live_endpoint(base, slug)?;
    }
    resolved.apply(deployment);
    Ok(())
}

fn live_endpoint(base: &str, slug: &str) -> Result<Url, OperationError> {
    Url::parse(&complete_url(Some(base))).map_err(|_error| {
        let name = slug.to_ascii_uppercase();
        provider_error(500, &format!("{name}_API_BASE is not a valid URL"))
    })
}

pub(super) fn resolve<'call>(
    target: &'call Deployment,
    slug: &str,
) -> Result<Cow<'call, Deployment>, OperationError> {
    let mut resolved = Cow::Borrowed(target);
    match slug {
        "xai" | "codestral" if !target.api_base.is_empty() => return Ok(resolved),
        "xai" => xai_chat::DEFAULT_API_BASE.clone_into(&mut resolved.to_mut().api_base),
        "codestral" => CODESTRAL_BASE.clone_into(&mut resolved.to_mut().api_base),
        _ => apply_mistral(resolved.to_mut())?,
    }
    if target.api_base.is_empty() {
        let base = resolved.api_base.trim_end_matches('/');
        let url = Url::parse(&format!("{base}/chat/completions"));
        resolved.to_mut().endpoint = url.map_err(|error| failed(error.to_string()))?;
    }
    Ok(resolved)
}

fn apply_mistral(target: &mut Deployment) -> Result<(), OperationError> {
    let runtime = target.self_hosted.as_deref();
    let empty = BTreeMap::new();
    let environment = runtime.map_or(&empty, |state| &state.environment);
    let settings = mistral_credentials::Raw::default()
        .convert(environment)
        .map_err(|error| failed(error.to_string()))?;
    let (base, key) = settings.resolve(
        runtime.and_then(|state| state.settings.api_base.as_deref()),
        runtime.and_then(|state| state.settings.api_key.as_ref()),
    );
    if target.api_base.is_empty() {
        base.clone_into(&mut target.api_base);
    }
    if target.api_key.is_none() {
        target.api_key = key.cloned();
    }
    Ok(())
}

use super::contract::{XaiMistralAuth, XaiMistralHttp, XaiMistralPrepared};
use super::{PreparedChat, PreparedHttp, PreparedRequest, TransformRetry, authorization_value};
use betterlite_openai::xai_identity::models_request;
use http::{HeaderMap, HeaderValue, Method, header::AUTHORIZATION};

pub(super) fn models(target: &Deployment) -> Result<PreparedRequest, OperationError> {
    let settings = loaded_identity(target);
    // discovery appends /v1/models literally, so only the deployment's own base belongs here
    let base = Some(target.api_base.as_str()).filter(|base| !base.is_empty());
    let plan = models_request(target.api_key.as_ref(), base, &settings)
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
    Ok(PreparedRequest::XaiMistral(XaiMistralPrepared::Http(
        Box::new(XaiMistralHttp {
            chat: Box::new(chat),
            stream: false,
            xai: true,
            search: None,
            failure: None,
            auth: XaiMistralAuth::ApiKey,
        }),
    )))
}

use super::{ChatOperation, ProxiedClient};
use crate::prepared::body::headers as body_headers;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Headers;
use std::borrow::Cow;

// LiteLLM merges the supplied headers into the call's, before its own credential takes the authorization slot
pub(super) fn supplied_headers(chat: &ChatOperation) -> Result<Headers, OperationError> {
    let response = chat.request.supplied_headers();
    let headers = response.map_err(body_headers::supplied_error)?;
    Ok(headers.unwrap_or_default())
}

pub(super) fn headers(
    deployment: &Deployment,
    chat: &ChatOperation,
) -> Result<HeaderMap, OperationError> {
    let mut headers = if let Some(text) = &chat.request.text_headers {
        let mut wire = HeaderMap::new();
        body_headers::insert_sources(&mut wire, body_headers::text_sources(text))?;
        wire
    } else {
        header_map(&supplied_headers(chat)?).map_err(|error| failed(error.to_string()))?
    };
    if let Some(key) = deployment.credential() {
        headers.insert(AUTHORIZATION, authorization_value(key.expose_secret())?);
        return Ok(headers);
    }
    if let Some(value) = headers.get_mut(AUTHORIZATION) {
        value.set_sensitive(true);
    }
    Ok(headers)
}

pub(super) async fn sign<'call>(
    plan: &'call XaiMistralHttp,
    deployment: &Deployment,
    client: &ProxiedClient,
) -> Result<Cow<'call, PreparedChat>, OperationError> {
    let chat = plan.chat.as_ref();
    // prepare decided the auth mode from the resolved key, so nothing here re-reads the deployment's credential
    if plan.auth != XaiMistralAuth::OAuth {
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
    outgoing.http.headers.remove(AUTHORIZATION);
    outgoing.http.headers.insert(AUTHORIZATION, credential);
    Ok(Cow::Owned(outgoing))
}

async fn oauth_target(
    deployment: &Deployment,
    client: &ProxiedClient,
) -> Result<(Url, HeaderValue), OperationError> {
    // the runtime's account is the one the Responses path refreshes under the same lock
    let runtime = deployment.subscription.as_deref().ok_or_else(|| {
        failed(String::from(
            "the xAI OAuth call has no shared subscription runtime",
        ))
    })?;
    let account = &runtime.xai_account;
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
    .map_err(|error| provider_error(401, &error))?;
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

// the xAI keys and base the config loaded; a call without the shared runtime has only its deployment's own
fn loaded_identity(target: &Deployment) -> xai_identity::Settings {
    target
        .subscription
        .as_deref()
        .map(|runtime| runtime.xai_account.identity.clone())
        .unwrap_or_default()
}
