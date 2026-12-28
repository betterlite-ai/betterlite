use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::{Call, Identity, Workers, internal, refused};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::bedrock_dispatch::runtime::Sources;
use crate::bedrock_other_dispatch::BedrockOtherRequest;
use crate::bedrock_other_dispatch::call::{
    BedrockOtherOperation, EmbeddingInput as Input, EmbeddingOperation,
};
use crate::bedrock_other_dispatch::execute::{Services, dispatch_embedding};
use crate::enterprise_ml_dispatch::call::signing_params;
use crate::enterprise_ml_dispatch::sagemaker::Tokenizer;
use crate::enterprise_ml_dispatch::transport::SharedCredentials;
use crate::operation::OperationRequest;
use crate::prepared::body::convert;
use betterlite_bedrock::aws_endpoints::provider::{BedrockEmbeddingProvider, embedding_provider};
use betterlite_bedrock::bedrock_embedding_io::credentials::ManagedRegionWorker;
use betterlite_bedrock::bedrock_embedding_io::transport::{
    ClientFactory, EmbeddingReply, EmbeddingRequest, EmbeddingTransport, ReplyRequest, Timeout,
    TransferError,
};
use betterlite_bedrock::embedding_call::{Clock, EmbeddingCallResponse, EmbeddingEnvironment};
use betterlite_bedrock::titan_embeddings::{cohere, multimodal, v2};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers, text_request};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::cohere_legacy_embedding::execute::LegacyEmbeddingTransport;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingInput, EmbeddingResponse};
use betterlite_prompts::arguments::json::{Json, Object};
use http::Method;

impl Clock for Sources {
    fn now(&self) -> SystemTime {
        (self.now)()
    }
}
#[derive(Clone, Copy)]
struct Client<'client> {
    client: &'client ProxiedClient,
    timeout: Duration,
}
impl ClientFactory for Client<'_> {
    type Client = Self;

    fn sync_client(&self, _timeout: Option<Timeout>) -> Self {
        *self
    }
    fn async_client(&self, _provider: &str, timeout: Option<Timeout>) -> Self {
        self.sync_client(timeout)
    }
}
impl LegacyEmbeddingTransport for Client<'_> {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        LegacyEmbeddingTransport::send(self.client, request).await
    }
}
impl EmbeddingTransport for Client<'_> {
    async fn post(&self, request: EmbeddingRequest) -> Result<EmbeddingReply, TransferError> {
        let http = &self.client.client;
        let (url, headers) = text_request(http, &Method::POST, &request.url, &request.headers)?;
        let outbound = OutboundRequest {
            url,
            method: Method::POST,
            query: Vec::new(),
            headers,
            body: RequestBody::Json(request.body),
            deadline: self.timeout,
        };
        let reply = self.send(outbound).await?;
        Ok(EmbeddingReply {
            status: reply.status,
            headers: text_headers(&reply.headers),
            body: reply.body,
            request: ReplyRequest {
                method: String::from("POST"),
                url: request.url,
            },
        })
    }
}

fn mapped(model: &str, options: Object) -> Object {
    let (typed, other) = options.into_iter().partition::<Object, _>(|(key, _)| {
        matches!(key.as_str(), "dimensions" | "encoding_format")
    });
    match (model, embedding_provider(model)) {
        ("amazon.titan-embed-text-v2:0", _) => v2::map_openai_params(&typed, other),
        ("amazon.titan-embed-image-v1", _) => multimodal::map_openai_params(&typed, other),
        (_, Some(BedrockEmbeddingProvider::Cohere)) => cohere::map_openai_params(&typed, other),
        _ => typed.into_iter().chain(other).collect(),
    }
}

fn operation<'call>(
    call: Call<'call>,
    identity: &Identity<'call>,
    headers: &'call [(String, String)],
) -> Result<EmbeddingOperation<'call>, EmbeddingError> {
    let runtime = identity.runtime;
    let input = match call.input {
        EmbeddingInput::Text(text) => Input::Text(text),
        EmbeddingInput::Texts(_) | EmbeddingInput::Tokens(_) | EmbeddingInput::TokenLists(_) => {
            Input::Multiple(call.texts()?)
        }
    };
    let mut options = mapped(call.model, call.options);
    if let Some(region) = &identity.settings.region_name {
        options.insert(String::from("aws_region_name"), Json::Text(region.clone()));
    }
    let deployment = call.deployment;
    Ok(EmbeddingOperation {
        model: call.model,
        input,
        optional_params: signing_params(&options).map_err(internal)?,
        api_base: call.base,
        extra_headers: Some(headers),
        api_key: deployment.api_key.as_ref(),
        timeout: Some(Timeout::Seconds(deployment.timeout.as_secs_f64())),
        aembedding: true,
        drop_params: deployment
            .drop_policy
            .drop_params
            .unwrap_or(deployment.global_drop_params),
        environment: EmbeddingEnvironment {
            variables: &runtime.credentials.native.environment,
            runtime_endpoint: runtime.endpoints.aws_bedrock_runtime_endpoint.as_deref(),
            bearer_token: identity.settings.bearer_token.as_ref(),
        },
    })
}

pub(super) async fn embed(
    mut call: Call<'_>,
    shared: &AnthropicRuntime,
    workers: &Workers,
    log: &mut LogContext<'_, '_>,
) -> Result<EmbeddingResponse, EmbeddingError> {
    let identity = call.credentials(shared)?;
    let region_worker = workers
        .region
        .get_or_try_init(|| async { ManagedRegionWorker::new() })
        .await
        .map_err(internal)?;
    let client = Client {
        client: call.client,
        timeout: call.deployment.timeout,
    };
    let services = Services {
        secrets: &shared.secrets.lookup,
        region_worker,
        source: &SharedCredentials { inner: &identity },
        factory: &client,
        transport: call.client,
        encoding: &Tokenizer {
            engine: shared.engine.clone(),
        },
        signing: &workers.signing,
        clock: Arc::new(identity.runtime.sources),
        files: &(),
    };
    let headers: Vec<_> = std::mem::take(&mut call.headers).into_iter().collect();
    let request = OperationRequest::BedrockOther(BedrockOtherRequest);
    let op = BedrockOtherOperation::Embedding(operation(call, &identity, &headers)?);
    let reply = dispatch_embedding(request, op, &services, log)
        .await
        .map_err(|error| error.status().map_or_else(|| internal(error), refused))?;
    match reply {
        EmbeddingCallResponse::Batch(answer) => convert(answer),
        EmbeddingCallResponse::Legacy(answer) => convert(answer),
    }
    .map_err(internal)
}
