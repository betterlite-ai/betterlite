use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers, Object};
use betterlite_openai::request::{EmbeddingRow, passthrough_headers};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};

use crate::azure_dispatch::{
    call_environment::PrepareWithSecrets as _, embedding::prepare_with_deployment,
};
use crate::compatible_embedding_call::credentials;
use crate::operation::embedding::{EXCLUDED, Supported, checked_request};
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::body::authorization_value;
use crate::prepared::body::convert;
use crate::prepared::body::headers::supplied_error;
use crate::prepared::body::headers::{deployment_source_headers, insert_headers, merged_sources};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::{Adapter as _, Provider};
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedPrepared, embedding::filter_extras};

use super::call::Composition;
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

// router.py spreads the row's remaining litellm_params under the call; credentials, prices and gateway controls stay out
#[must_use]
pub fn is_row_option(name: &str) -> bool {
    let secret = ["key", "secret", "token", "password", "credential", "cost"]
        .into_iter()
        .any(|part| name.contains(part));
    let scoped = ["aws_", "vertex_", "watsonx_", "azure_", "oci_"]
        .into_iter()
        .any(|prefix| name.starts_with(prefix));
    let control = EXCLUDED.split_whitespace().any(|arg| arg == name);
    !secret && !scoped && !control && name != "model" && !is_litellm_owned_kwarg(name)
}

#[must_use]
pub const fn present_text(value: Option<&str>) -> Option<&str> {
    match value {
        Some(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

// The azure_ad_token and all header maps travel beside the request, so no Debug print of a request carries a credential.
#[derive(Default)]
pub struct Transport {
    pub token: Option<SecretString>,
    pub headers: Headers,
    // main.py's merged headers and extra_headers, without the SDK's default_headers
    pub caller: Headers,
    pub extra_headers: Option<Headers>,
}

pub fn merged_request(
    request: &EmbeddingRequest,
    row: EmbeddingRow,
) -> Result<(EmbeddingRequest, Transport), OperationError> {
    let mut merged = request.clone();
    row.fill_defaults(&mut merged).map_err(supplied_error)?;
    let fields = &mut merged.passthrough;
    let token = fields.shift_remove("azure_ad_token");
    let given: Option<String> = token.map(convert).transpose()?.flatten();
    let maps = [row.headers, row.extra_headers.clone()];
    let caller = passthrough_headers(fields, None, maps.clone()).map_err(supplied_error)?;
    let headers = passthrough_headers(fields, row.default_headers, maps).map_err(supplied_error)?;
    let extra = fields.shift_remove("extra_headers");
    let supplied: Option<Headers> = extra.map(convert).transpose()?.flatten();
    for key in ["headers", "default_headers"] {
        fields.shift_remove(key);
    }
    let transport = Transport {
        token: given.map(SecretString::from).or(row.azure_ad_token),
        headers,
        caller,
        extra_headers: supplied.or(row.extra_headers),
    };
    Ok((merged, transport))
}

impl Transport {
    // main.py passes the merged map as extra_headers to the Studio, Vertex, OCI, Bedrock and OpenAI-like branches and only its extra_headers to the regional ones; the listed adapters merge it themselves and every other branch gets none.
    pub fn route(
        &mut self,
        slug: &str,
        request: &mut EmbeddingRequest,
    ) -> Result<(), OperationError> {
        let map = match slug {
            "hosted_vllm" => {
                self.headers.clone_from(&self.caller);
                None
            }
            "gemini" | "vertex_ai" | "oci" | "bedrock" | "openai_like" | "llamafile"
            | "lm_studio" => Some(&self.caller),
            "volcengine" | "dashscope" | "qwencloud" | "qwen_ai_platform" => {
                self.extra_headers.as_ref()
            }
            "openai" | "azure" | "together_ai" | "nvidia_nim" | "litellm_proxy" | "cohere"
            | "cohere_chat" | "edenai" | "openrouter" | "vercel_ai_gateway" => None,
            _ => {
                self.headers.clear();
                None
            }
        };
        if let Some(selected) = map.filter(|values| !values.is_empty()) {
            let headers = convert(selected)?;
            request
                .passthrough
                .insert("extra_headers".to_owned(), headers);
        }
        Ok(())
    }

    pub async fn prepare(
        self,
        provider: &Provider,
        operation: &OperationRequest,
        deployment: &mut Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if let Provider::Azure(adapter) = provider {
            return prepare_with_deployment(adapter, operation, deployment, self).await;
        }
        // Gateway rows use an empty base for absence, so the OpenAI URL is always intentional here.
        if let Provider::Compatible(adapter) = provider
            && adapter.provider == ProviderId::OpenaiLike
        {
            credentials::stage(deployment).await?;
            return provider.prepare(operation, deployment, catalog);
        }
        let prepared = provider
            .prepare_with_secrets(operation, deployment, catalog)
            .await?;
        self.apply(prepared)
    }

    // main.py hands the OpenAI SDK the headers with extra_headers merged over them, which replace the SDK's own
    pub fn apply(self, mut prepared: PreparedRequest) -> Result<PreparedRequest, OperationError> {
        if let PreparedRequest::Embedding(chat) = &mut prepared {
            insert_headers(&mut chat.http.headers, Some(&self.headers))?;
        }
        if let PreparedRequest::HostedPlatform(hosted) = &mut prepared {
            insert_headers(&mut hosted.chat.http.headers, Some(&self.headers))?;
        }
        if let PreparedRequest::EmbeddingRerank(call) = &mut prepared {
            call.apply_headers(&self.headers)?;
        }
        Ok(prepared)
    }
}

// The self-hosted gateway excludes extra_headers from its options and constructs the shared handler only at send time.
pub async fn execute_embedding(
    provider: &Provider,
    client: &ProxiedClient,
    prepared: &PreparedRequest,
    deployment: &Deployment,
    operation: &OperationRequest,
) -> Result<Upstream, OperationError> {
    if let PreparedRequest::SelfHosted(SelfHostedPrepared::Shared(shared)) = prepared
        && let OperationRequest::Embedding(embedding) = operation
    {
        let headers = passthrough_headers(&embedding.request.passthrough, None, [None, None])
            .map_err(supplied_error)?;
        let format = embedding
            .request
            .passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str());
        return Box::pin(shared.send_with_headers(client, deployment, &headers, format)).await;
    }
    provider.execute(client, prepared, deployment).await
}

pub fn checked_input(
    mut request: EmbeddingRequest,
    slug: &str,
    deployment: &Deployment,
    bypasses_adapter: bool,
) -> Result<EmbeddingRequest, OperationError> {
    if Supported::should_check(slug, &deployment.model, bypasses_adapter) {
        return checked_request(&request, slug, deployment);
    }
    if request.passthrough.is_empty() || SelfHosted::from_slug(slug).is_none() {
        return Ok(request);
    }
    filter_extras(&mut request, slug)?;
    // Validate only free-text formats here because the self-hosted adapter checks typed parameters.
    if request.passthrough.contains_key("encoding_format") {
        let mut format = request.clone();
        format.dimensions = None;
        format.user = None;
        format.passthrough.retain(|name, _| {
            matches!(
                name.as_str(),
                "encoding_format"
                    | "drop_params"
                    | "additional_drop_params"
                    | "allowed_openai_params"
            )
        });
        let checked = checked_request(&format, slug, deployment)?;
        request.passthrough.shift_remove("encoding_format");
        forward_format(&mut request, slug, checked)?;
    }
    Ok(request)
}

// Llamafile reads a named option while the other compatible adapters flatten extra_body.
fn forward_format(
    request: &mut EmbeddingRequest,
    slug: &str,
    mut checked: EmbeddingRequest,
) -> Result<(), OperationError> {
    let name = String::from("encoding_format");
    let Some(value) = checked.passthrough.shift_remove(&name) else {
        return Ok(());
    };
    let fields = &mut request.passthrough;
    if slug == "llamafile" {
        fields.insert(name, value);
    } else {
        let extra = fields
            .shift_remove("extra_body")
            .filter(|item| !item.is_null());
        let mut overrides: Object = extra.map(convert).transpose()?.unwrap_or_default();
        overrides.entry(name).or_insert(value);
        fields.insert(String::from("extra_body"), convert(overrides)?);
    }
    Ok(())
}
