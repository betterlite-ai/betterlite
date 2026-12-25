use super::{Deployment, OperationError, failed};
use crate::operation::{OperationRequest, RequestKind};
use crate::provider::credentials::{Passed, Read, Resolved};
use crate::provider::subscription::provider_error;
use betterlite_config::sections::{Section as _, mistral_credentials, xai_identity};
use betterlite_openai::xai_chat;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use url::Url;

const CODESTRAL_DEFAULT_BASE: &str = "https://codestral.mistral.ai/v1";

// one slug's get_llm_provider chain: how it reads its base variable, the public base after it, and its key variable
struct Chain {
    base: Read,
    default_base: &'static str,
    key: Read,
}

// the chat order reads XAI_API_KEY and never the generic litellm key
const XAI_CHAIN: Chain = Chain {
    base: Read::SecretStr("XAI_API_BASE"),
    default_base: xai_chat::DEFAULT_API_BASE,
    key: Read::SecretStr("XAI_API_KEY"),
};

const CODESTRAL_CHAIN: Chain = Chain {
    base: Read::Secret("CODESTRAL_API_BASE"),
    default_base: CODESTRAL_DEFAULT_BASE,
    key: Read::SecretStr("CODESTRAL_API_KEY"),
};

// xai and codestral chat, stream and embedding calls read their provider variables here; a native request or a call without the regional runtime reads nothing
pub(super) async fn credentials(
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    if matches!(request.kind(), RequestKind::Other) {
        return Ok(());
    }
    let Some(runtime) = deployment.regional.clone() else {
        return Ok(());
    };
    let Some(slug) = deployment
        .model
        .split_once('/')
        .map(|(prefix, _)| prefix.to_owned())
    else {
        return Ok(());
    };
    resolve_live(deployment, &slug, &runtime.secrets).await
}

// get_llm_provider's xai and codestral arms read the base before the key, and each name only when the deployment carries no value of its own
pub(super) async fn resolve_live(
    deployment: &mut Deployment,
    slug: &str,
    secrets: &LiveSecrets,
) -> Result<(), OperationError> {
    let chain = match slug {
        "xai" => XAI_CHAIN,
        "codestral" => CODESTRAL_CHAIN,
        _ => return Ok(()),
    };
    let passed = Passed::from(&*deployment);
    let api_base = if passed.api_base.is_some() {
        None
    } else {
        let named = chain.base.value(secrets).await?;
        let base = named.map(|text| text.expose_secret().to_owned());
        Some(base.unwrap_or_else(|| chain.default_base.to_owned()))
    };
    // xAI's chat order puts the loaded litellm.xai_key before XAI_API_KEY; Python's `or` skips an empty one
    let module_key = if slug == "xai" {
        loaded_identity(deployment)
            .xai_key
            .filter(|key| !key.expose_secret().is_empty())
    } else {
        None
    };
    let api_key = match (passed.api_key, module_key) {
        (Some(_), _) => None,
        (None, Some(key)) => Some(key),
        (None, None) => chain.key.value(secrets).await?,
    };
    if let Some(base) = api_base {
        fill_base(deployment, base)?;
    }
    Resolved {
        api_key,
        api_base: None,
    }
    .apply(deployment);
    Ok(())
}

// a caller that runs no credential stage gets the xai or codestral public base and keeps its key as it came; mistral still reads its settings
pub(super) fn resolve(target: &Deployment, slug: &str) -> Result<Deployment, OperationError> {
    let mut resolved = target.clone();
    let (base, key) = match slug {
        "xai" => (xai_chat::DEFAULT_API_BASE.to_owned(), None),
        "codestral" => (CODESTRAL_DEFAULT_BASE.to_owned(), None),
        _ => mistral_target(target)?,
    };
    if target.api_base.is_empty() {
        fill_base(&mut resolved, base)?;
    }
    resolved.api_key = resolved.api_key.or(key);
    Ok(resolved)
}

fn mistral_target(target: &Deployment) -> Result<(String, Option<SecretString>), OperationError> {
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
    Ok((base.to_owned(), key.cloned()))
}

// a filled base and the chat endpoint it answers, so the two never disagree
fn fill_base(deployment: &mut Deployment, base: String) -> Result<(), OperationError> {
    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    deployment.endpoint = Url::parse(&url).map_err(|error| failed(error.to_string()))?;
    deployment.api_base = base;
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
