use super::{
    Call, Composition, EmbeddingInput, EmbeddingResponse, Error, Headers, Object, ProxiedClient,
    convert, header_map, internal, refused,
};
use crate::foundry_dispatch::credentials::Globals;
use crate::foundry_dispatch::embedding::{Call as FoundryCall, DispatchError, dispatch};
use betterlite_azure::image_transport::{ImageRequest, ImageTransport};
use betterlite_config::sections::foundry_credentials::{API_BASE_VAR, API_KEY_VAR};
use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_foundry::embeddings::call::{
    EmbeddingClientFactory, TextEmbedding, TextEmbeddingCall, projected_headers,
};
use betterlite_foundry::embeddings::error::FoundryEmbeddingError as Fault;
use betterlite_foundry::embeddings::reply::{EmbeddingReply, decode_foundry_embedding};
use betterlite_foundry::embeddings::request::FoundryEmbeddingOptions;
use betterlite_http::client_kind::ClientKind;
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
use serde::Serialize;
use std::{mem, time::Duration};
type Answer = Result<(EmbeddingResponse, HeaderMap), Error>;

impl EmbeddingClientFactory for Call<'_> {
    type Client = ProxiedClient;
    fn sync_client(&self, timeout: Duration) -> Self::Client {
        let mut client = self.client.clone();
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
    input: &'call EmbeddingInput,
    #[serde(flatten)]
    options: &'call FoundryEmbeddingOptions,
}
impl TextEmbedding for Call<'_> {
    async fn embed(&self, call: TextEmbeddingCall<'_>) -> Result<EmbeddingReply, Fault> {
        let base = call.api_base.ok_or(Fault::ApiBaseMissing)?;
        let url = format!("{}/embeddings", base.trim_end_matches('/'));
        let key = call.api_key.ok_or(Fault::ApiKeyMissing)?.expose_secret();
        let auth = Headers::from([("authorization".to_owned(), format!("Bearer {key}"))]);
        let headers = header_map(&auth).map_err(|source| Fault::Header {
            name: "authorization",
            source,
        })?;
        let body = serde_json::to_vec(&Text {
            model: call.model,
            input: self.input,
            options: call.options,
        })
        .map_err(|source| Fault::Encode { source })?;
        let request = ImageRequest::new(Method::POST, url.clone(), headers, body);
        let response = ImageTransport::send(&self.async_client(call.timeout), request)
            .await
            .map_err(|source| Fault::Transport { url, source })?;
        if !(200..300).contains(&response.status) {
            return Err(Fault::Provider {
                status: response.status,
            });
        }
        let mut reply = decode_foundry_embedding(&response.body)?;
        reply.additional_headers = projected_headers(&response.headers);
        Ok(reply)
    }
}

pub(super) async fn embed(call: Call<'_>, azure: &Composition) -> Answer {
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
async fn send(mut call: Call<'_>, globals: &Globals<'_>) -> Answer {
    let request = FoundryCall {
        model: call.model,
        input: call.texts()?,
        options: FoundryEmbeddingOptions {
            input_type: None,
            truncate: None,
            passthrough: mem::take(&mut call.options),
        },
        api_base: call.base,
        api_key: call.deployment.api_key.as_ref(),
        params: &Object::new(),
        timeout: call.deployment.timeout,
        mode: ClientKind::Asynchronous,
    };
    let reply = dispatch(&request, globals, None, &call, &call)
        .await
        .map_err(failure)?;
    let projected: Headers = convert(reply.additional_headers).map_err(internal)?;
    let headers = projected
        .into_iter()
        .map(|(key, value)| (key.trim_start_matches("llm_provider-").to_owned(), value))
        .collect();
    Ok((
        EmbeddingResponse {
            data: reply.data,
            model: reply.model.unwrap_or_else(|| call.model.to_owned()),
            object: reply.object,
            usage: reply.usage,
        },
        header_map(&headers).map_err(internal)?,
    ))
}
fn failure(error: DispatchError) -> Error {
    if let DispatchError::Embedding(Fault::Provider { status } | Fault::ReplyError { status }) =
        error
    {
        return refused(status, HeaderMap::new());
    }
    if matches!(error, DispatchError::Embedding(Fault::ApiKeyMissing)) {
        return Error::MissingApiKey;
    }
    internal(error)
}
