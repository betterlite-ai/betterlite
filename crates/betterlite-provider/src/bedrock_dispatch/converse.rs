use super::credentials::attempt_settings;
use super::gateway::{classified, malformed, unavailable};
use super::runtime::{call_values, regions, signing_settings};
use super::transform::{Environment, Inputs};
use super::wire::{Signed, signing};
use betterlite_bedrock::{
    converse_call::{
        ConverseOutput, PendingCall, buffered::BufferedTail, error::ConverseCallError, finish,
        prepare::CallPlan,
    },
    converse_usage::transform::ReasoningTokenCounter,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_prompts::message_content::Message;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use std::convert::Infallible;

use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::agentcore_stream::adapter::header_pairs;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::converse_call::{
    ConverseAssembly, ConverseCall, ConverseDeps, ConverseEnvironment, converse_call,
    transport::{ConverseClientFactory, ConverseSigner, StreamClient},
};
use betterlite_bedrock::converse_request::{
    ConverseMedia, ConverseMessageSettings, ConverseSettings,
};
use betterlite_bedrock::converse_response::wire::ModelResponse;
use betterlite_bedrock::credentials::{
    CredentialSource, chain::AwsCredentialChain, error::CredentialError,
};
use betterlite_http::{error::HttpError, proxy::transport_error::TransportError};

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

use betterlite_prompts::arguments::json::Object;
use futures_util::FutureExt as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(super) struct Identity<'runtime>(
    pub(super) &'runtime AwsCredentialChain,
    pub(super) &'runtime AwsSettings,
    pub(super) &'runtime Deployment,
);
impl CredentialSource for Identity<'_> {
    #[rustfmt::skip]
    async fn resolve( &self, _settings: AwsSettings, region: String, ) -> Result<Credentials, CredentialError> {
        self.0.resolve(signing_settings(self.1, self.2), region).boxed().await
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
        let mut builder = self
            .0
            .client
            .post(request.url)
            .body(request.body)
            .timeout(request.timeout.unwrap_or(self.0.limits.read_timeout));
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        let outbound = builder.build().map_err(TransportError::Build)?;
        let reply = self
            .0
            .execute_buffered(outbound, self.0.limits.body_bytes)
            .await
            .map_err(|error| {
                if matches!(error, HttpError::Timeout) {
                    TransferError::Timeout
                } else {
                    TransferError::Failed(TransportError::Rejected(error))
                }
            })?;
        Ok(RerankHttpReply {
            status: reply.status,
            headers: header_pairs(&reply.headers),
            body: reply.body,
        })
    }
#[rustfmt::skip]
    async fn post_with_logging( &self, request: RerankHttpRequest, _logging: &LoggingState, ) -> Result<RerankHttpReply, TransferError> {
        self.post(request).await
    }
}
#[rustfmt::skip]
pub(super) async fn prepare<'env>( input: &Inputs<'_>, shared: &AnthropicRuntime, environment: &mut Environment<'env>, catalogs: &CatalogSources<'env>, settings: ConverseSettings<'_>, ) -> Result<Signed, OperationError> {
    let runtime = input.runtime;
    let loaded = runtime.settings.deployments.get(input.index).ok_or_else(unavailable)?;
    let (aws, _) = attempt_settings(loaded, input.chat, input.deployment)?;
    let sources=runtime.sources; let now=(sources.now)();
    let gateway = Gateway { client: &runtime.remote.client, signed: Mutex::new(None) }; let betas = shared.beta.matrix().await;
    let deps = ConverseDeps {
        credentials: &Identity(&runtime.credentials, &aws, input.deployment), signer: &gateway, factory: &gateway,
        supplied_buffered: None, supplied_stream: None, ids: Arc::new(sources),
        clock: sources.clock,
        redactor: &shared.redactor, betas: &betas, now,
    };
    let call = input.call;
    let headers: Vec<_> = call.headers.iter().map(|(key, value)| (key.clone(), value.clone())).collect();
    let messages:Vec<_>=convert(&input.chat.request.messages)?;
    let mut request=call_input(input, settings,&messages,&headers)?;
    let assembly = ConverseAssembly {
        environment, lookup: shared, catalogs, packaged: &shared.catalog, model_cost: &call.price_map,
        media: ConverseMedia { remote: &runtime.remote, new_id: &|| (sources.clock.next_id)().to_string() },
    };
    let plan=converse_call(&mut request,&deps,assembly).await.map_err(failure)?;
    let response = plan.response_settings();
    let (json_mode, fake) = (response.json_mode, response.fake_stream);
    let signed=gateway.signed.into_inner().unwrap_or_else(PoisonError::into_inner).ok_or_else(unavailable)?;
    Ok(Signed{warnings:Vec::new(),request:signed,plan:Some(Box::new(plan)),fake,json_mode})
}
fn failure(error: ConverseCallError) -> OperationError {
    if let ConverseCallError::Signing(source) = error {
        return signing(source);
    }
    classified(error.status(), error)
}

#[rustfmt::skip]
pub(super) fn call_settings<'call>( input: &'call Inputs<'_>, shared: &AnthropicRuntime, ) -> ConverseSettings<'call> {
    ConverseSettings {
        global_drop: input.deployment.global_drop_params,
        messages: ConverseMessageSettings {
            modify_params: shared.request_flags.modify_params,
            neutralize_orphans: input.runtime.converse.resolve(input.index),
        },
        request_metadata: input.runtime.policy.as_ref(),
    }
}

#[rustfmt::skip]
fn call_input<'request>(input:&'request Inputs<'_>, settings:ConverseSettings<'request>,messages:&'request [Message],headers:&'request [(String,String)])->Result<ConverseCall<'request>,OperationError>{
    let call=input.call;
    let runtime=input.runtime;
    let sources=runtime.sources;
    let now=(sources.now)();
    let aws=runtime.settings.deployments.get(input.index).ok_or_else(unavailable)?;
    let values=call_values(runtime,aws,input.deployment);
    let mut region_inputs=regions(aws,values);
    let mut params:Object=convert(&call.metadata)?;
    params.insert("custom_prompt_dict".to_owned(), convert(&call.prompts)?);
    let mut optional_params=call.optional.clone();
    // _get_aws_region_name reads the attempt's own region before any environment fallback
    let (routed, _) = attempt_settings(aws, input.chat, input.deployment)?;
    match &routed.region_name {
        Some(region) => { optional_params.insert("aws_region_name".to_owned(),convert(region)?); }
        // a dropped region never enters optional_params, so only the model and AWS_REGION_NAME remain
        None => region_inputs.environment_region_name = values.region_name,
    }
    Ok(ConverseCall {
        model: &call.model, messages,
        optional_params, litellm_params: params,
        extra_headers: Some(headers),
        api_base: call.api_base.as_deref(), api_key: call.api_key.as_ref(), timeout: None,
        acompletion: true, control: input.chat.control, skip_pre_call_logging: false, settings, now,
        model_response: ModelResponse {
            id: format!("chatcmpl-{}",(sources.clock.next_id)()), created: (sources.clock.now)(), model: call.model.clone(),
            object: "chat.completion".to_owned(), system_fingerprint: None, choices: Vec::new(),
            usage: None, service_tier: None, trace: None,
        },
        environment: ConverseEnvironment {
            region_name: region_inputs.environment_region_name,
            region: region_inputs.environment_region, session_region: region_inputs.session_region,
            runtime_endpoint: values.runtime_endpoint, bearer_token: values.bearer,
        },
    })
}

struct Estimate(CollectedCounter);
impl ReasoningTokenCounter for Estimate {
    type Failure = Infallible;
    fn count_reasoning_tokens(&self, text: &str) -> Result<i64, Infallible> {
        Ok(self.0.count_reasoning_tokens(text).unwrap_or_else(|error| {
            tracing::warn!(%error,"Bedrock reasoning token estimate unavailable");
            0
        }))
    }
}

#[rustfmt::skip]
pub(super) fn response(input:&Inputs<'_>,shared:&AnthropicRuntime,plan:&CallPlan,reply:RerankHttpReply,log:LogContext<'_, '_>)->Result<ModelResponse,OperationError>{
    let call=call_input(input,call_settings(input,shared),&[],&[])?;
    let counter=Estimate(CollectedCounter{engine:shared.engine.clone()});
    let tail=BufferedTail{now:call.now,ids:&input.runtime.sources,counter:&counter,log};
    let ConverseOutput::Reply(result)=finish(&call,plan,PendingCall::Reply(reply),tail).map_err(malformed)? else{return Err(unavailable());};
    Ok(result.response)
}
