use super::{Deployment, OperationError, failed};
use crate::compatible_providers::credentials::{Link, first_set};
use crate::provider::credentials::{Passed, Resolved};
use crate::provider::subscription::provider_error;
use betterlite_config::sections::{Section as _, mistral_credentials, xai_identity};
use betterlite_openai::xai_chat;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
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
        // The gateway's provider globals carry litellm_settings.xai_key separately from the generic key.
        let loaded = deployment
            .anthropic
            .as_ref()
            .and_then(|runtime| runtime.credentials.xai_key.as_ref());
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
    Ok(Resolved { api_base, api_key })
}

pub(super) fn apply(deployment: &mut Deployment, resolved: Resolved) -> Result<(), OperationError> {
    if let Some(base) = resolved.api_base.as_deref() {
        let url = format!("{}/chat/completions", base.trim_end_matches('/'));
        deployment.endpoint = Url::parse(&url).map_err(|error| failed(error.to_string()))?;
    }
    resolved.apply(deployment);
    Ok(())
}

pub(super) fn resolve(target: &Deployment, slug: &str) -> Result<Deployment, OperationError> {
    let mut resolved = target.clone();
    let missing = |base: &str| target.api_base.is_empty().then(|| base.to_owned());
    let api_base = match slug {
        "xai" => missing(xai_chat::DEFAULT_API_BASE),
        "codestral" => missing(CODESTRAL_BASE),
        _ => {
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
            resolved.api_key = resolved.api_key.or_else(|| key.cloned());
            missing(base)
        }
    };
    apply(
        &mut resolved,
        Resolved {
            api_base,
            api_key: None,
        },
    )?;
    Ok(resolved)
}

use super::contract::{XaiMistralAuth, XaiMistralHttp, XaiMistralPrepared};
use super::{PreparedChat, PreparedHttp, PreparedRequest, TransformRetry, authorization_value};
use betterlite_openai::xai_identity::models_request;
use http::{HeaderMap, HeaderValue, Method, header::AUTHORIZATION};
use secrecy::ExposeSecret as _;

pub(super) fn models(target: &Deployment) -> Result<PreparedRequest, OperationError> {
    let empty = BTreeMap::new();
    let environment = target
        .self_hosted
        .as_deref()
        .map_or(&empty, |state| &state.environment);
    let settings = xai_identity::Raw::default()
        .convert(environment)
        .map_err(|error| failed(error.to_string()))?;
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
use betterlite_core::xai_mistral::oauth::Account;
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
    let mut headers =
        header_map(&supplied_headers(chat)?).map_err(|error| failed(error.to_string()))?;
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
    let empty = BTreeMap::new();
    let env = deployment
        .self_hosted
        .as_deref()
        .map_or(&empty, |state| &state.environment);
    // the runtime's lock serializes this refresh with the Responses path's
    let runtime = deployment.subscription.as_deref().ok_or_else(|| {
        failed(String::from(
            "the xAI OAuth call has no shared subscription runtime",
        ))
    })?;
    let account = Account::from_env(env, runtime).map_err(|error| failed(error.to_string()))?;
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
