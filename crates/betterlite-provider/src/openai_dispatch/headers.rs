use std::collections::BTreeMap;

use betterlite_context::non_default_params::Params;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::request::passthrough_headers;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};

use crate::azure_dispatch::{call_environment::PrepareWithSecrets as _, prepare_with_deployment};
use crate::embedding_rerank_providers::{Common, embedding};
use crate::operation::embedding::RowOptions;
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::body::authorization_value;
use crate::prepared::body::convert;
use crate::prepared::body::headers::supplied_error;
use crate::prepared::body::headers::{deployment_source_headers, insert_headers, merged_sources};
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

use super::call::{Composition, Resolved};
use super::error::OpenAiProviderError;

// completion() takes the supplied headers or else the extra headers, then litellm.headers, and the extra headers win a shared name.
#[must_use]
pub fn resolved_headers(
    composition: &Composition,
    supplied: Option<&Headers>,
    extra: Option<&Headers>,
) -> Option<Headers> {
    let base = supplied
        .filter(|map| !map.is_empty())
        .or_else(|| extra.filter(|map| !map.is_empty()))
        .or_else(|| {
            composition
                .globals_headers
                .as_ref()
                .filter(|map| !map.is_empty())
        });
    merge_headers(base, extra)
}

// The first map is the base and the second wins a shared name; an absent map keeps the other one as it is.
#[must_use]
pub fn merge_headers(base: Option<&Headers>, over: Option<&Headers>) -> Option<Headers> {
    let mut merged = base.cloned();
    if let Some(overrides) = over {
        merged.get_or_insert_default().extend(overrides.clone());
    }
    merged
}

pub fn chat_headers(
    deployment: &Deployment,
    supplied: Option<&Headers>,
    experimental: bool,
) -> Result<HeaderMap, OpenAiProviderError> {
    let entries = supplied.cloned().unwrap_or_default().into_iter().collect();
    let sources = merged_sources(Headers::new(), &entries);
    let headers = deployment_source_headers(deployment, sources, experimental);
    headers.map_err(OpenAiProviderError::from)
}

pub fn embedding_headers(
    deployment: &Deployment,
    extra: Option<&Headers>,
) -> Result<HeaderMap, OperationError> {
    let authorization = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        authorization_value(authorization.expose_secret())?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    insert_headers(&mut headers, extra)?;
    Ok(headers)
}

#[must_use]
pub const fn present_text(value: Option<&str>) -> Option<&str> {
    match value {
        Some(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

// main.py logs the map completion() resolved; under the experimental handler B504's validate_environment first writes the key and the content type into it.
#[must_use]
pub fn logged_chat_headers(
    composition: &Composition,
    credentials: &Resolved,
    headers: Option<&Headers>,
) -> Option<Headers> {
    // a call without caller headers passed None, and validate_environment mutated its own fresh map instead
    let mut logged = headers.cloned()?;
    if !composition.provider.experimental_handler {
        return Some(logged);
    }
    if let Some(key) = credentials.api_key.as_ref() {
        logged.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
    }
    if !logged
        .keys()
        .any(|name| name.as_str() == "content-type" || name.as_str() == "Content-Type")
    {
        logged.insert(
            String::from("Content-Type"),
            String::from("application/json"),
        );
    }
    Some(logged)
}

// The azure_ad_token and all header maps travel beside the request, so no Debug print of a request carries a credential.
#[derive(Default)]
pub struct Transport {
    pub token: Option<SecretString>,
    pub headers: Headers,
}

impl Transport {
    pub(crate) fn extract(
        merged: &mut EmbeddingRequest,
        row: RowOptions,
    ) -> Result<Self, OperationError> {
        let fields = &mut merged.passthrough;
        let token = fields.shift_remove("azure_ad_token");
        let given: Option<String> = token.map(convert).transpose()?.flatten();
        let headers = passthrough_headers(
            fields,
            row.default_headers,
            [row.headers, row.extra_headers],
        )
        .map_err(supplied_error)?;
        for key in ["headers", "extra_headers", "default_headers"] {
            fields.shift_remove(key);
        }
        Ok(Self {
            token: given.map(SecretString::from).or(row.azure_ad_token),
            headers,
        })
    }

    pub async fn prepare(
        self,
        (provider, slug): (&Provider, &str),
        operation: &OperationRequest,
        deployment: &mut Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if let Provider::Azure(adapter) = provider {
            return prepare_with_deployment(adapter, operation, deployment, self).await;
        }
        if let Ok(id @ (ProviderId::Cohere | ProviderId::CohereChat)) = slug.parse()
            && let OperationRequest::Embedding(input) = operation
        {
            provider.credentials(operation, deployment).await?;
            return self.cohere(id, &input.request, deployment);
        }
        let prepared = provider
            .prepare_with_secrets(operation, deployment, catalog)
            .await?;
        self.apply(prepared)
    }

    // Cohere consumes the headers while building its own request, before the HTTP call is sealed.
    fn cohere(
        &self,
        provider: ProviderId,
        request: &EmbeddingRequest,
        deployment: &Deployment,
    ) -> Result<PreparedRequest, OperationError> {
        let runtime =
            deployment
                .regional
                .as_ref()
                .ok_or_else(|| OperationError::UnavailableAdapter {
                    provider: provider.to_string(),
                })?;
        let settings = &runtime.embedding_rerank;
        let common = Common {
            provider,
            model: &deployment.model,
            api_key: deployment.api_key.as_ref(),
            api_base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
            headers: Some(&self.headers),
            extra_headers: &Headers::new(),
            settings: &settings.provider,
            host: &settings.host,
            environment: &BTreeMap::new(),
            timeout: deployment.timeout,
        };
        Ok(PreparedRequest::EmbeddingRerank(embedding::prepare(
            &common, request,
        )?))
    }

    // main.py hands the OpenAI SDK the headers with extra_headers merged over them, which replace the SDK's own
    pub fn apply(self, mut prepared: PreparedRequest) -> Result<PreparedRequest, OperationError> {
        if let PreparedRequest::Embedding(chat) = &mut prepared {
            insert_headers(&mut chat.http.headers, Some(&self.headers))?;
        } else if let PreparedRequest::HostedPlatform(hosted) = &mut prepared {
            insert_headers(&mut hosted.chat.http.headers, Some(&self.headers))?;
        }
        Ok(prepared)
    }
}

const TYPED: [&str; 5] = ["model", "input", "dimensions", "user", "encoding_format"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    OpenAi,
    Azure,
    Cohere,
    Mistral,
    Vertex,
    Standard,
}

impl Wire {
    const fn passthrough(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &["headers", "extra_headers", "encoding_format"],
            Self::Cohere => &["encoding_format"],
            // The Mistral adapter reads this list again, so a call override must still shadow the deployment list.
            Self::Mistral => &["additional_drop_params"],
            Self::Azure => &[
                "api_base",
                "api_key",
                "api_version",
                "encoding_format",
                "timeout",
                "max_retries",
            ],
            Self::Vertex => &["vertex_credentials", "vertex_ai_credentials"],
            Self::Standard => &[],
        }
    }

    pub(crate) fn sent_request(
        self,
        request: &EmbeddingRequest,
        returned: Params,
        deployment: &Deployment,
    ) -> Result<EmbeddingRequest, OperationError> {
        let openai = self == Self::OpenAi;
        let mut sent = request.clone();
        let retained = self.passthrough();
        sent.passthrough
            .retain(|name, _value| retained.contains(&name.as_str()));
        sent.dimensions = sent
            .dimensions
            .filter(|_| returned.contains_key("dimensions"));
        sent.user = sent.user.filter(|_| returned.contains_key("user"));
        if !openai && !returned.contains_key("encoding_format") {
            sent.encoding_format = None;
            sent.passthrough.shift_remove("encoding_format");
        }
        for (name, value) in returned {
            if !TYPED.contains(&name.as_str()) {
                sent.passthrough.insert(name, convert(value)?);
            }
        }
        if openai
            && sent.encoding_format.is_none()
            && sent
                .passthrough
                .get("encoding_format")
                .and_then(|value| value.as_str())
                .is_none_or(str::is_empty)
            && let Some(text) = deployment
                .regional
                .as_ref()
                .and_then(|runtime| runtime.hosted.embedding_format.as_deref())
        {
            sent.passthrough
                .insert(String::from("encoding_format"), convert(text)?);
        }
        Ok(sent)
    }
}
