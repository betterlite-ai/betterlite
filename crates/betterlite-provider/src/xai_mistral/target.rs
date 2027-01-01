use super::{Deployment, OperationError, OperationRequest, failed};
use crate::compatible_providers::credentials::{Chains, Link, first_set, read_chains};
use crate::provider::credentials::{Passed, Purpose, Resolved};
use crate::provider::subscription::provider_error;
use betterlite_config::sections::xai_identity;
use betterlite_openai::chat_choices::endpoint::complete_url;
use betterlite_openai::mistral_options::DEFAULT_API_BASE as MISTRAL_BASE;
use betterlite_openai::xai_chat;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use url::Url;

const CODESTRAL_BASE: &str = "https://codestral.mistral.ai/v1";

// the provider prefixes this adapter serves, each with its own chains and public base
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arm {
    Xai,
    Codestral,
    Mistral,
}

impl Arm {
    pub(super) fn of(slug: &str) -> Option<Self> {
        match slug {
            "xai" => Some(Self::Xai),
            "codestral" => Some(Self::Codestral),
            "mistral" => Some(Self::Mistral),
            _ => None,
        }
    }

    // the public base and the variable that overrides it
    const fn base(self) -> (&'static str, &'static str) {
        match self {
            Self::Xai => (xai_chat::DEFAULT_API_BASE, "XAI_API_BASE"),
            Self::Codestral => (CODESTRAL_BASE, "CODESTRAL_API_BASE"),
            Self::Mistral => (MISTRAL_BASE, "MISTRAL_API_BASE"),
        }
    }
}

pub(super) async fn resolve_live(
    deployment: &Deployment,
    arm: Arm,
    purpose: Purpose,
    secrets: &LiveSecrets,
) -> Result<Resolved, OperationError> {
    let passed = Passed::from(deployment);
    let mut chains = live_chains(deployment, arm, purpose);
    if passed.api_key.is_some() {
        chains.key.clear();
    }
    if passed.api_base.is_some() {
        chains.base.clear();
    }
    // _complete_mistral reads its key before its base, while the xai and codestral arms read the base first
    match arm {
        Arm::Mistral => read_chains(&chains, secrets).await,
        Arm::Xai | Arm::Codestral => {
            let base = first_set(&chains.base, secrets).await?;
            let api_key = first_set(&chains.key, secrets).await?;
            let api_base = base.map(|text| text.expose_secret().to_owned());
            Ok(Resolved { api_key, api_base })
        }
    }
}

// the links each arm reads once the deployment's own key or base is unset
fn live_chains(deployment: &Deployment, arm: Arm, purpose: Purpose) -> Chains<'_> {
    let (public, variable) = arm.base();
    match arm {
        Arm::Xai => {
            let subscription = deployment.subscription.as_ref();
            let loaded =
                subscription.and_then(|runtime| runtime.xai_account.identity.xai_key.as_ref());
            Chains {
                key: vec![Link::Key(loaded), Link::Variable("XAI_API_KEY")],
                base: vec![Link::Variable(variable), Link::Text(Some(public))],
            }
        }
        Arm::Codestral => Chains {
            key: vec![Link::Variable("CODESTRAL_API_KEY")],
            base: vec![Link::Secret(variable), Link::Text(Some(public))],
        },
        Arm::Mistral => mistral_chains(deployment, purpose),
    }
}

// _complete_mistral reads litellm.api_key and litellm.api_base before its variables
fn mistral_chains(deployment: &Deployment, purpose: Purpose) -> Chains<'_> {
    let litellm = deployment
        .self_hosted
        .as_deref()
        .map(|runtime| &runtime.settings);
    let litellm_key = Link::Key(litellm.and_then(|settings| settings.api_key.as_ref()));
    if purpose == Purpose::Embedding {
        // the embedding arm reads no MISTRAL_API_BASE, so resolve gives an empty base the public one
        return Chains {
            key: vec![litellm_key, Link::Variable("MISTRAL_API_KEY")],
            base: Vec::new(),
        };
    }
    let litellm_base = Link::Text(litellm.and_then(|settings| settings.api_base.as_deref()));
    Chains {
        key: vec![litellm_key, Link::Secret("MISTRAL_API_KEY")],
        base: vec![
            litellm_base,
            Link::Secret("MISTRAL_API_BASE"),
            Link::Text(Some(MISTRAL_BASE)),
        ],
    }
}

pub(super) async fn fill_live(
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    let served = deployment
        .model
        .split_once('/')
        .and_then(|(slug, _)| Arm::of(slug));
    let regional = deployment.regional.as_deref();
    let (Some(arm), Some(purpose), Some(runtime)) = (served, Purpose::of(request), regional) else {
        return Ok(());
    };
    let resolved = resolve_live(deployment, arm, purpose, &runtime.secrets).await?;
    if let Some(base) = &resolved.api_base {
        let (_, variable) = arm.base();
        let url = Url::parse(&complete_url(Some(base)));
        deployment.endpoint =
            url.map_err(|_error| provider_error(500, &format!("{variable} is not a valid URL")))?;
    }
    resolved.apply(deployment);
    Ok(())
}

// a caller that never ran the credential stage keeps its key, and an empty base takes the public one
pub(super) fn resolve(
    target: &Deployment,
    arm: Arm,
) -> Result<Cow<'_, Deployment>, OperationError> {
    let mut resolved = Cow::Borrowed(target);
    if !target.api_base.is_empty() {
        return Ok(resolved);
    }
    let (base, _) = arm.base();
    let url = Url::parse(&format!("{base}/chat/completions"));
    let owned = resolved.to_mut();
    base.clone_into(&mut owned.api_base);
    owned.endpoint = url.map_err(|error| failed(error.to_string()))?;
    Ok(resolved)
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
