use std::collections::BTreeMap;
use std::error::Error;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::model_credentials::CredentialSource;

// httpx's get on the provider's /files route, timed out after this many seconds
pub const FILES_API_PROBE_TIMEOUT_SECONDS: f64 = 5.0;

// LITELLM_EXECUTED_BATCH_PROVIDERS: the providers a LiteLLM-executed batch can run on
pub const EXECUTED_BATCH_PROVIDERS: [&str; 1] = ["hosted_vllm"];

#[async_trait]
pub trait FilesApiProbe {
    async fn lacks_files_api(&self, api_base: &str, api_key: Option<&str>) -> bool;
}

#[async_trait]
pub trait HttpGetter {
    type Error: Error + Send + Sync + 'static;

    async fn get(
        &self,
        url: &str,
        headers: Option<&BTreeMap<String, String>>,
        timeout_seconds: f64,
    ) -> Result<u16, Self::Error>;
}

#[derive(Debug, Clone, Copy)]
pub struct HttpFilesApiProbe<Getter> {
    pub getter: Getter,
}

// upstream_lacks_files_api: one GET of {api_base}/files, a 404 means the provider has no Files API
#[async_trait]
impl<Getter> FilesApiProbe for HttpFilesApiProbe<Getter>
where
    Getter: HttpGetter + Sync,
{
    async fn lacks_files_api(&self, api_base: &str, api_key: Option<&str>) -> bool {
        let url = format!("{}/files", api_base.trim_end_matches('/'));
        let headers = api_key
            .filter(|key| !key.is_empty())
            .map(|key| BTreeMap::from([("Authorization".to_owned(), format!("Bearer {key}"))]));
        match self
            .getter
            .get(&url, headers.as_ref(), FILES_API_PROBE_TIMEOUT_SECONDS)
            .await
        {
            Ok(status) => status == 404,
            Err(_failure) => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Upstream {
    pub api_base: String,
    pub api_key: Option<SecretString>,
}

// _provider_of: get_llm_provider(model)[1], with an unmappable model answering no provider
#[must_use]
pub fn provider_of(model: Option<&Json>, context: &ResolutionContext<'_>) -> Option<String> {
    let Some(Json::Text(model)) = model else {
        return None;
    };
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    resolve(&request, context)
        .ok()
        .map(|resolved| resolved.provider.slug().to_owned())
}

// litellm_executed_provider_of: an explicit provider wins over the model prefix and must be in the set
#[must_use]
pub fn executed_provider_of(
    credentials: &JsonObject,
    context: &ResolutionContext<'_>,
) -> Option<&'static str> {
    let provider = match text_field(credentials, "custom_llm_provider") {
        Some(explicit) => explicit.to_owned(),
        None => provider_of(credentials.get("model"), context)?,
    };
    EXECUTED_BATCH_PROVIDERS
        .iter()
        .copied()
        .find(|known| *known == provider)
}

// _upstream_of: the base and key get_llm_provider resolves for the provider, or none without a base
#[must_use]
pub fn upstream_of(
    credentials: &JsonObject,
    provider: &str,
    context: &ResolutionContext<'_>,
) -> Option<Upstream> {
    let Some(Json::Text(model)) = credentials.get("model") else {
        return None;
    };
    let api_base = text_field(credentials, "api_base");
    let api_key = text_field(credentials, "api_key").map(SecretString::from);
    let request = ResolutionRequest {
        model,
        custom_llm_provider: Some(provider),
        api_base,
        api_key: api_key.as_ref(),
    };
    let resolved = resolve(&request, context).ok()?;
    Some(Upstream {
        api_base: resolved.api_base?,
        api_key: resolved.api_key,
    })
}

// litellm_executed_provider_for: the provider only when its upstream has no Files API of its own
pub async fn executed_provider_for(
    credentials: &JsonObject,
    probe: &dyn FilesApiProbe,
    context: &ResolutionContext<'_>,
) -> Option<&'static str> {
    let provider = executed_provider_of(credentials, context)?;
    let upstream = upstream_of(credentials, provider, context)?;
    let api_key = upstream.api_key.as_ref().map(|key| key.expose_secret());
    let lacks_files_api = probe.lacks_files_api(&upstream.api_base, api_key).await;
    if lacks_files_api {
        Some(provider)
    } else {
        None
    }
}

// resolve_litellm_executed_provider: the router's deployment credentials, then the same decision
pub async fn resolve_executed_provider<Source>(
    source: &Source,
    model: &str,
    team_id: Option<&str>,
    probe: &dyn FilesApiProbe,
    context: &ResolutionContext<'_>,
) -> Result<Option<&'static str>, Source::Error>
where
    Source: CredentialSource,
{
    let Some(credentials) = source.credentials_with_provider(model, team_id)? else {
        return Ok(None);
    };
    Ok(executed_provider_for(&credentials, probe, context).await)
}

fn text_field<'values>(values: &'values JsonObject, name: &str) -> Option<&'values str> {
    match values.get(name) {
        Some(Json::Text(text)) => Some(text),
        Some(Json::Bool(_))
        | Some(Json::Number(_))
        | Some(Json::List(_))
        | Some(Json::Object(_))
        | Some(Json::Null)
        | None => None,
    }
}
