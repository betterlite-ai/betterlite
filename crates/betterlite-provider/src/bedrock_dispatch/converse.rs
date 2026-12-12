use super::gateway::{rejected, unavailable};
use super::transform::{Environment, Inputs};
use super::wire::http;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::{Upstream, body::convert};
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::agentcore_stream::{UuidV4, adapter::header_pairs};
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::converse_call::{
    ConverseAssembly, ConverseCall, ConverseDeps, ConverseEnvironment, converse_call,
    transport::{ConverseClientFactory, ConverseSigner, StreamClient},
};
use betterlite_bedrock::converse_request::{ConverseMedia, ConverseSettings};
use betterlite_bedrock::converse_response::wire::ModelResponse;
use betterlite_bedrock::credentials::{
    CredentialSource, chain::AwsCredentialChain, error::CredentialError,
};
use betterlite_bedrock::invoke_events::DecoderClock;
use betterlite_bedrock::rerank::transport::{
    RerankHttpReply, RerankHttpRequest, RerankTransport, TransferError,
};
use betterlite_bedrock::signing::{
    endpoint::{RequestHeaders, request_headers},
    error::SigningError,
    request::AwsSignedRequest,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_prompts::arguments::json::Object;
use futures_util::FutureExt as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

struct Identity<'runtime>(&'runtime AwsCredentialChain, &'runtime AwsSettings);
impl CredentialSource for Identity<'_> {
    async fn resolve(
        &self,
        _settings: AwsSettings,
        region: String,
    ) -> Result<Credentials, CredentialError> {
        self.0.resolve(self.1.clone(), region).boxed().await
    }
}

// B610 keeps its CallPlan private. Retain the signed wire at the signing boundary for B010's send.
struct Gateway<'runtime> {
    client: &'runtime ProxiedClient,
    signed: Mutex<Option<AwsSignedRequest>>,
}
impl ConverseSigner for Gateway<'_> {
    fn sign(&self, request: RequestHeaders<'_>) -> Result<AwsSignedRequest, SigningError> {
        let signed = request_headers(request)?;
        *self.signed.lock().unwrap_or_else(PoisonError::into_inner) = Some(AwsSignedRequest {
            method: signed.method.clone(),
            url: signed.url.clone(),
            headers: signed.headers.clone(),
            body: signed.body.clone(),
        });
        Ok(signed)
    }
}
impl ConverseClientFactory for Gateway<'_> {
    type Buffered = Buffered;
    fn buffered(&self, _kind: ClientKind, _timeout: Option<Duration>) -> Buffered {
        Buffered(self.client.clone())
    }
    fn stream(&self, _kind: ClientKind, timeout: Option<Duration>) -> StreamClient {
        StreamClient {
            handler: Arc::new(self.client.clone()),
            timeout: timeout.unwrap_or(self.client.limits.read_timeout),
        }
    }
}
struct Buffered(ProxiedClient);
impl RerankTransport for Buffered {
    async fn post(&self, request: RerankHttpRequest) -> Result<RerankHttpReply, TransferError> {
        let signed = AwsSignedRequest {
            method: "POST".to_owned(),
            url: request.url,
            headers: request.headers,
            body: request.body,
        };
        let chat = http(
            signed,
            request.timeout.unwrap_or(self.0.limits.read_timeout),
        )
        .map_err(transfer)?;
        let Upstream::Buffered(reply) = chat.send(&self.0, false).await.map_err(transfer)? else {
            return Err(TransferError::Timeout);
        };
        Ok(RerankHttpReply {
            status: reply.status,
            headers: header_pairs(&reply.headers),
            body: reply.body,
        })
    }
    async fn post_with_logging(
        &self,
        request: RerankHttpRequest,
        _logging: &LoggingState,
    ) -> Result<RerankHttpReply, TransferError> {
        self.post(request).await
    }
}
fn transfer(error: OperationError) -> TransferError {
    if let OperationError::Http { source } = error {
        TransferError::Failed(source)
    } else {
        TransferError::Timeout
    }
}

#[rustfmt::skip]
pub(super) async fn prepare<'env>(
    input: &Inputs<'_>, shared: &AnthropicRuntime, environment: &mut Environment<'env>,
    catalogs: &CatalogSources<'env>, settings: ConverseSettings<'_>,
) -> Result<AwsSignedRequest, OperationError> {
    let runtime = input.runtime;
    let aws = runtime.settings.deployments.get(input.index).ok_or_else(unavailable)?;
    let endpoints = &runtime.endpoints; let now = SystemTime::now();
    let gateway = Gateway { client: &runtime.remote.client, signed: Mutex::new(None) }; let betas = shared.beta.matrix().await;
    let deps = ConverseDeps {
        credentials: &Identity(&runtime.credentials, aws), signer: &gateway, factory: &gateway,
        supplied_buffered: None, supplied_stream: None, ids: Arc::new(UuidV4),
        clock: DecoderClock { next_id: Uuid::new_v4, now: system_clock },
        redactor: &shared.redactor, betas: &betas, now,
    };
    let call = input.call;
    let headers: Vec<_> = call.headers.iter().map(|(key, value)| (key.clone(), value.clone())).collect();
    let mut params = Object::new();
    params.insert("custom_prompt_dict".to_owned(), convert(&call.prompts)?);
    let mut request = ConverseCall {
        model: &call.model, messages: &convert::<_, Vec<_>>(&input.chat.request.messages)?,
        optional_params: call.optional.clone(), litellm_params: params,
        extra_headers: Some(&headers),
        api_base: call.api_base.as_deref(), api_key: call.api_key.as_ref(), timeout: None,
        acompletion: true, control: input.chat.control, skip_pre_call_logging: false, settings, now,
        model_response: ModelResponse {
            id: (shared.new_id)(), created: system_clock(), model: call.model.clone(),
            object: "chat.completion".to_owned(), system_fingerprint: None, choices: Vec::new(),
            usage: None, service_tier: None, trace: None,
        },
        environment: ConverseEnvironment {
            region_name: aws.region_name.as_deref().or(endpoints.aws_region_name.as_deref()),
            region: endpoints.aws_region.as_deref(), session_region: endpoints.session_region.as_deref(),
            runtime_endpoint: endpoints.aws_bedrock_runtime_endpoint.as_deref(), bearer_token: aws.bearer_token.as_ref(),
        },
    };
    let assembly = ConverseAssembly {
        environment, lookup: shared, catalogs, packaged: &shared.catalog, model_cost: &call.price_map,
        media: ConverseMedia { remote: &runtime.remote, new_id: &shared.new_id },
    };
    converse_call(&mut request, &deps, assembly).await.map_err(rejected)?;
    gateway.signed.into_inner().unwrap_or_else(PoisonError::into_inner).ok_or_else(unavailable)
}
