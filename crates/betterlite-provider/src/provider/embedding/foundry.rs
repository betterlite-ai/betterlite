use std::time::Duration;

use super::{Call, internal, refused};
use crate::azure_dispatch::call::Composition;
use crate::foundry_dispatch::credentials::Globals;
use crate::foundry_dispatch::embedding::{Call as FoundryCall, DispatchError, dispatch};
use betterlite_azure::image_transport::{ImageRequest, ImageTransport};
use betterlite_config::sections::foundry_credentials::{API_BASE_VAR, API_KEY_VAR};
use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_foundry::embeddings::call::{
    EmbeddingClientFactory, TextEmbedding, TextEmbeddingCall, projected_headers,
};
use betterlite_foundry::embeddings::error::FoundryEmbeddingError;
use betterlite_foundry::embeddings::reply::{EmbeddingReply, decode_foundry_embedding};
use betterlite_foundry::embeddings::request::FoundryEmbeddingOptions;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingResponse};
use betterlite_prompts::arguments::json::{Json, Object};
use http::{HeaderMap, HeaderValue, Method, header};
use secrecy::ExposeSecret as _;
use serde::Serialize;

struct Client<'client>(&'client ProxiedClient);

impl EmbeddingClientFactory for Client<'_> {
    type Client = ProxiedClient;

    fn sync_client(&self, timeout: Duration) -> Self::Client {
        let mut client = self.0.clone();
        client.limits.read_timeout = timeout;
        client
    }
    fn async_client(&self, timeout: Duration) -> Self::Client {
        self.sync_client(timeout)
    }
}
#[derive(Serialize)]
struct Text<'call> {
    model: &'call str,
    input: &'call [String],
    #[serde(flatten)]
    options: &'call FoundryEmbeddingOptions,
}
impl TextEmbedding for Client<'_> {
    async fn embed(
        &self,
        call: TextEmbeddingCall<'_>,
    ) -> Result<EmbeddingReply, FoundryEmbeddingError> {
        let base = call.api_base.ok_or(FoundryEmbeddingError::ApiBaseMissing)?;
        let key = call.api_key.ok_or(FoundryEmbeddingError::ApiKeyMissing)?;
        let url = format!("{}/embeddings", base.trim_end_matches('/'));
        let body = serde_json::to_vec(&Text {
            model: call.model,
            input: call.input,
            options: call.options,
        })
        .map_err(|source| FoundryEmbeddingError::Encode { source })?;
        let mut headers = HeaderMap::new();
        let credential = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
            .map_err(|source| FoundryEmbeddingError::Header {
                name: "authorization",
                source: http::Error::from(source),
            })?;
        headers.insert(header::AUTHORIZATION, credential);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let request = ImageRequest::new(Method::POST, url.clone(), headers, body);
        let response = ImageTransport::send(&self.async_client(call.timeout), request)
            .await
            .map_err(|source| FoundryEmbeddingError::Transport { url, source })?;
        if !(200..300).contains(&response.status) {
            return Err(FoundryEmbeddingError::Provider {
                status: response.status,
            });
        }
        let mut reply = decode_foundry_embedding(&response.body)?;
        reply.additional_headers = projected_headers(&response.headers);
        Ok(reply)
    }
}

pub(super) async fn embed(
    call: Call<'_>,
    azure: &Composition,
) -> Result<EmbeddingResponse, EmbeddingError> {
    let key = azure.secret(API_KEY_VAR);
    let credentials = EntraParams::default().deployment_settings(&azure.environment);
    let globals = Globals {
        api_base: azure.globals.api_base.as_deref(),
        api_key: azure.globals.api_key.as_ref(),
        environment_api_base: azure.environment.get(API_BASE_VAR).map(String::as_str),
        environment_api_key: key.as_ref(),
        headers: azure.globals.headers.as_ref(),
        environment: &azure.environment,
        credentials: &credentials,
        refresh_enabled: false,
        sources: &NoSources,
        token_provider: None,
    };
    send(call, &globals).await
}

async fn send(call: Call<'_>, globals: &Globals<'_>) -> Result<EmbeddingResponse, EmbeddingError> {
    let mut params = Object::new();
    let name = format!("AZURE_AD_TOKEN/{}", call.deployment.model_id);
    if let Some(token) = globals.environment.get(&name) {
        params.insert(String::from("azure_ad_token"), Json::Text(token.clone()));
    }
    let client = Client(call.client);
    let request = FoundryCall {
        model: call.model,
        input: call.texts()?,
        options: FoundryEmbeddingOptions {
            input_type: None,
            truncate: None,
            passthrough: call.options,
        },
        api_base: call.base,
        api_key: call.deployment.api_key.as_ref(),
        params: &params,
        timeout: call.deployment.timeout,
        mode: ClientKind::Asynchronous,
    };
    let reply = dispatch(&request, globals, None, &client, &client)
        .await
        .map_err(failure)?;
    Ok(EmbeddingResponse {
        data: reply.data,
        model: reply.model.unwrap_or_else(|| call.model.to_owned()),
        object: reply.object,
        usage: reply.usage,
    })
}

fn failure(error: DispatchError) -> EmbeddingError {
    if let DispatchError::Embedding(source) = &error {
        if let FoundryEmbeddingError::Provider { status }
        | FoundryEmbeddingError::ReplyError { status } = source
        {
            return refused(*status);
        }
        if matches!(source, FoundryEmbeddingError::ApiKeyMissing) {
            return EmbeddingError::MissingApiKey;
        }
    }
    internal(error)
}
