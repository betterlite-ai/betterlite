use std::{collections::BTreeMap, error::Error, io::Error as IoError};

use betterlite_core::api::speech_providers::operations::check_extra_headers;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::chat_content::{Mode, RefuseDownloads};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::edenai_chat;
use betterlite_openai::edenai_common::{
    EdenAiEnv, PROVIDER, RESPONSE_COST_HEADER, reported_cost_from_bytes, resolve_api_base,
};
use betterlite_openai::edenai_embedding;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};
use betterlite_openai::request::HeaderEntries;
use http::{HeaderMap, HeaderValue, Method};
use serde::Serialize;
use serde_json::Error as JsonError;
use url::Url;

use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatOperation, EmbeddingOperation, OperationError, OperationRequest, OperationResult,
    RequestKind, success,
};
use crate::prepared::body::headers::CallerHeaders as _;
use crate::prepared::body::headers::{HostedAuth, supplied_error, wire_headers};
use crate::prepared::body::{chat_fields, convert};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::provider::credentials::{Passed, read_failure};
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;
use crate::transform_retry::TransformRetry;

use super::context::EdenLookup;

pub(crate) mod stream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdenAi;

impl Adapter for EdenAi {
    const NAME: &'static str = PROVIDER;

    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        let Some(runtime) = &deployment.regional else {
            return Ok(());
        };
        let lookup = match request.kind() {
            RequestKind::Chat(_) | RequestKind::Stream(_) => EdenLookup::Chat,
            RequestKind::Embedding(_) => EdenLookup::Authenticated,
            RequestKind::Other => return Ok(()),
        };
        let passed = Passed::from(&*deployment);
        let env = lookup
            .environment(
                &runtime.secrets,
                passed.api_key,
                runtime.keys.api_key.as_ref(),
                passed.api_base,
            )
            .await
            .map_err(read_failure)?;
        if passed.api_key.is_none() {
            deployment.api_key = env.global_api_key.or(env.api_key);
        }
        if let Some(base) = env.api_base {
            deployment.api_base = base;
        }
        Ok(())
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        match request.kind() {
            RequestKind::Chat(chat) => {
                prepare_chat(chat, deployment, catalog).map(PreparedRequest::Chat)
            }
            RequestKind::Stream(chat) => {
                prepare_chat(chat, deployment, catalog).map(PreparedRequest::Stream)
            }
            RequestKind::Embedding(embedding) => {
                prepare_embedding(embedding, deployment).map(PreparedRequest::Embedding)
            }
            RequestKind::Other => Err(OperationError::UnsupportedOperation {
                provider: PROVIDER.to_owned(),
                operation: "provider endpoint".to_owned(),
            }),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        Ok(match prepared.send(client).await? {
            Upstream::Streaming(raw) => Upstream::Streaming(stream::with_cost(raw)),
            Upstream::Buffered(mut raw) => {
                if let Some(cost) = reported_cost_from_bytes(&raw.body)
                    && let Ok(value) = HeaderValue::try_from(cost.normalize().to_string())
                {
                    raw.headers.insert(RESPONSE_COST_HEADER, value);
                }
                Upstream::Buffered(raw)
            }
            anthropic @ Upstream::Anthropic(_) => anthropic,
        })
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if let PreparedRequest::Embedding(call) = prepared
            && let Upstream::Buffered(raw) = upstream
        {
            let response = success(raw)?;
            let mut answer = edenai_embedding::transform_response(&response.body)
                .map_err(|error| failure(error.status_code(), error.to_string()))?;
            if let Some(model) = &call.client_model {
                answer.response.model.clone_from(model);
            }
            return Ok(OperationResult::Embedding(Box::new(answer.response)));
        }
        OpenAi.decode(prepared, upstream)
    }
}

fn prepare_chat(
    chat: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<Box<PreparedChat>, OperationError> {
    let request = &chat.request;
    let mut entries = request.caller_entries().map_err(supplied_error)?;
    if entries.is_empty()
        && let Some(global) = deployment
            .regional
            .as_ref()
            .and_then(|runtime| runtime.keys.headers.as_ref())
    {
        entries.extend(global.clone());
    }
    let passed = Passed::from(deployment);
    if passed.api_key.is_some() {
        entries.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
    }
    let headers = wire_headers(&HostedAuth::Keyed(passed.api_key), &entries, deployment)?;
    let base = resolve_api_base(passed.api_base, &EdenAiEnv::default());
    let mut fields = chat_fields(request, &chat.model, catalog, deployment)?;
    fields.shift_remove("model");
    fields.shift_remove("messages");
    let input = edenai_chat::TransformInput {
        model: &chat.model,
        messages: &request.messages,
        optional_params: &convert(fields)?,
        environment: &BTreeMap::new(),
        downloads: &RefuseDownloads,
    };
    let body = edenai_chat::transform_request(&input, Mode::AsyncSubclass)
        .map_err(|error| failure(error.status_code(), error.to_string()))?;
    let url = gpt_complete_url(Some(&base));
    prepared(deployment, request.model.clone(), &url, headers, &body)
}

fn prepare_embedding(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<Box<PreparedChat>, OperationError> {
    let request = &embedding.request;
    let mapped = edenai_embedding::map_openai_params(&convert(request)?, &Object::new());
    let supplied = |name| -> Result<HeaderEntries, OperationError> {
        serde_json::from_value::<Option<HeaderEntries>>(
            request.passthrough.get(name).cloned().unwrap_or_default(),
        )
        .map(Option::unwrap_or_default)
        .map_err(|error| failure(400, error.to_string()))
    };
    let mut headers = supplied("headers")?;
    headers.extend(supplied("extra_headers")?);
    check_extra_headers(&headers)
        .map_err(|_full| failure(400, "the request headers exceed the size limit".to_owned()))?;
    let input = edenai_embedding::TransformInput {
        model: &embedding.model,
        input: &request.input,
        optional_params: &mapped,
        headers: &headers.into_iter().collect(),
        api_key: deployment.api_key.as_ref(),
        api_base: Passed::from(deployment).api_base,
        env: &EdenAiEnv::default(),
    };
    let plan = edenai_embedding::plan_embedding(&input)
        .map_err(|error| failure(error.status_code(), error.to_string()))?;
    let wire = header_map(&plan.headers).map_err(encode_error)?;
    let model = request.model.clone();
    prepared(deployment, model, &plan.url, wire, &plan.body)
}

fn prepared<Body>(
    deployment: &Deployment,
    client_model: Option<String>,
    endpoint: &str,
    headers: HeaderMap,
    body: &Body,
) -> Result<Box<PreparedChat>, OperationError>
where
    Body: Serialize,
{
    let url = Url::parse(endpoint).map_err(encode_error)?;
    let bytes = serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })?;
    Ok(Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: bytes,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model,
    }))
}

fn encode_error<E>(error: E) -> OperationError
where
    E: Error + Send + Sync + 'static,
{
    OperationError::Encode {
        source: JsonError::io(IoError::other(error)),
    }
}

fn failure(status: u16, message: String) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: message.into_bytes(),
        }),
    }
}
