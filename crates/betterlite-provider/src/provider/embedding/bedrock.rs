use super::{
    Call, Error, Identity, Json, LogContext as Log, ManagedRegionWorker, Object, ProxiedClient,
    Reply, Tokenizer, UpstreamResponse, Workers, convert, header_map, internal, invalid, refused,
};
use crate::bedrock_dispatch::gateway::stream_failure::stream_error;
use crate::bedrock_dispatch::runtime::Sources;
use crate::bedrock_other_dispatch::BedrockOtherRequest;
use crate::bedrock_other_dispatch::call::{
    BedrockOtherOperation, EmbeddingInput as Input, EmbeddingOperation,
};
use crate::bedrock_other_dispatch::error::BedrockOtherError as Fault;
use crate::bedrock_other_dispatch::execute::{Services, dispatch_embedding};
use crate::enterprise_ml_dispatch::{call::signing_params, transport::SharedCredentials};
use crate::operation::OperationRequest;
use betterlite_bedrock::aws_endpoints::provider::{
    BedrockEmbeddingProvider as Family, embedding_provider,
};
use betterlite_bedrock::bedrock_embedding_io::error::EmbeddingIoError::Provider;
use betterlite_bedrock::bedrock_embedding_io::transport::{
    ClientFactory, EmbeddingReply, EmbeddingRequest, EmbeddingTransport, ReplyRequest, Timeout,
    TransferError,
};
use betterlite_bedrock::embedding_call::error::EmbeddingCallError::{Cohere, Embedding};
use betterlite_bedrock::embedding_call::{Clock, EmbeddingCallResponse, EmbeddingEnvironment};
use betterlite_bedrock::marengo_embeddings::params::map_openai_params;
use betterlite_bedrock::marengo_three::is_marengo_3_model;
use betterlite_bedrock::titan_embeddings::{cohere, multimodal, v2};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers, text_request};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::cohere_legacy_embedding::error::CohereLegacyEmbeddingError as Legacy;
use betterlite_openai::cohere_legacy_embedding::execute::LegacyEmbeddingTransport;
use http::Method;
use std::{convert::Infallible, mem, sync::Arc, time::SystemTime};

impl Clock for Sources {
    fn now(&self) -> SystemTime {
        (self.now)()
    }
}
#[derive(Clone, Copy)]
struct Client<'client>(&'client ProxiedClient);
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
        LegacyEmbeddingTransport::send(self.0, request).await
    }
}
impl EmbeddingTransport for Client<'_> {
    async fn post(&self, request: EmbeddingRequest) -> Result<EmbeddingReply, TransferError> {
        let http = &self.0.client;
        let (url, headers) = text_request(http, &Method::POST, &request.url, &request.headers)?;
        let elapsed = self.0.limits.read_timeout;
        let outbound = OutboundRequest {
            url,
            method: Method::POST,
            query: Vec::new(),
            headers,
            body: RequestBody::Json(request.body),
            deadline: elapsed,
        };
        let reply = self.send(outbound).await.map_err(|error| {
            if let TransportError::Deadline(_) | TransportError::ConnectTimeout(_) = error {
                TransferError::Timeout { elapsed }
            } else {
                TransferError::Failed(error)
            }
        })?;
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
fn mapped(model: &str, options: Object) -> Result<Object, Error> {
    let (typed, other) = options.into_iter().partition::<Object, _>(|(key, _)| {
        matches!(key.as_str(), "dimensions" | "encoding_format")
    });
    Ok(match (model, embedding_provider(model)) {
        (_, Some(Family::Twelvelabs)) => {
            let params = map_openai_params(
                is_marengo_3_model(Some(model)),
                &convert(typed).map_err(internal)?,
                convert(other).map_err(internal)?,
            );
            return convert(params).map_err(internal);
        }
        ("amazon.titan-embed-text-v2:0", _) => v2::map_openai_params(&typed, other),
        ("amazon.titan-embed-image-v1", _) => multimodal::map_openai_params(&typed, other),
        (_, Some(Family::Cohere)) => cohere::map_openai_params(&typed, other),
        _ => typed.into_iter().chain(other).collect(),
    })
}
fn operation<'call>(
    call: Call<'call>,
    identity: &Identity<'call>,
    headers: &'call [(String, String)],
) -> Result<EmbeddingOperation<'call>, Error> {
    let runtime = identity.runtime;
    let input = Input::Multiple(call.texts()?);
    let mut options = mapped(call.model, call.options)?;
    if let Some(region) = &identity.settings.region_name {
        options.insert(String::from("aws_region_name"), Json::Text(region.clone()));
    }
    let deployment = call.deployment;
    let drop_params = deployment.drop_policy.drop_params;
    Ok(EmbeddingOperation {
        model: call.model,
        input,
        optional_params: signing_params(&options).map_err(internal)?,
        api_base: call.base,
        extra_headers: Some(headers),
        api_key: deployment.api_key.as_ref(),
        timeout: Some(Timeout::Seconds(deployment.timeout.as_secs_f64())),
        aembedding: true,
        drop_params: drop_params.unwrap_or(deployment.global_drop_params),
        environment: EmbeddingEnvironment {
            variables: &runtime.credentials.native.environment,
            runtime_endpoint: runtime.endpoints.aws_bedrock_runtime_endpoint.as_deref(),
            bearer_token: identity.settings.bearer_token.as_ref(),
        },
    })
}

pub(super) async fn embed(mut call: Call<'_>, workers: &Workers, log: &mut Log<'_, '_>) -> Reply {
    let identity = call.credentials()?;
    let region = &workers.region;
    let worker = region.get_or_try_init(|| async { ManagedRegionWorker::new() });
    let mut bounded = call.client.clone();
    let count = call.texts()?.len();
    let model = call.model;
    let batch = embedding_provider(model) == Some(Family::Cohere);
    let requests = if batch { 1 } else { count };
    let size = serde_json::to_vec(&call.options).map_err(internal)?.len();
    let inputs = serde_json::to_vec(call.input).map_err(internal)?.len();
    let limit = bounded.limits.body_bytes;
    if count > 2048 || size.saturating_mul(requests).saturating_add(inputs) > limit {
        return Err(invalid("input batch size"));
    }
    bounded.limits.body_bytes = limit.checked_div(requests).unwrap_or(limit);
    bounded.limits.read_timeout = call.deployment.timeout;
    let engine = call.shared.engine.clone();
    let services = Services {
        secrets: &call.shared.secrets.lookup,
        region_worker: worker.await.map_err(internal)?,
        source: &SharedCredentials { inner: &identity },
        factory: &Client(&bounded),
        transport: &bounded,
        encoding: &Tokenizer { engine },
        signing: &workers.signing,
        clock: Arc::new(identity.runtime.sources),
        files: &(),
    };
    let headers: Vec<_> = mem::take(&mut call.headers).into_iter().collect();
    let request = OperationRequest::BedrockOther(BedrockOtherRequest);
    let op = BedrockOtherOperation::Embedding(operation(call, &identity, &headers)?);
    let reply = dispatch_embedding(request, op, &services, log).await;
    match reply.map_err(|error| failure(model, error))? {
        EmbeddingCallResponse::Batch(answer) => convert(answer),
        EmbeddingCallResponse::Legacy(answer) => convert(answer),
    }
    .map_err(internal)
}
fn failure(model: &str, error: Fault<Infallible>) -> Error {
    let Some(status) = error.status() else {
        return internal(error);
    };
    let (message, pairs) =
        if let Fault::Embedding(Embedding(Provider { error: source, .. })) = error {
            (source.error.message, source.response_headers)
        } else if let Fault::Embedding(Cohere(Legacy::Status(source))) = error {
            (source.message, source.headers.unwrap_or_default())
        } else {
            (String::new(), Vec::new())
        };
    let code = stream_error("bedrock", model, status, &message).status;
    header_map(&pairs.into_iter().collect()).map_or_else(internal, |headers| refused(code, headers))
}
