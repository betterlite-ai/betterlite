use super::runtime::BedrockRuntime;
use super::transform::Inputs;
use super::{BedrockChat, BedrockChatPrepared, BedrockChatResult, Call, Completion, compose};
use super::{frames, mapping, nova, reply, runtime_route, selection, wire};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::bedrock_dispatch_contract::{BedrockAwsSettings, BedrockPlanRequest};
use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind, success,
};
use crate::prepared::body::{chat_request_fields, convert, parameter_policy};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_bedrock::model_routes::{BedrockRoute, ParamMap, ParamValue};
use betterlite_bedrock::{
    agentcore_stream::transport::StreamHead, converse_response::environment::should_fake_stream,
};
use betterlite_models::params::ParameterError;
use futures_util::FutureExt as _;
use std::error::Error as Cause;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;

use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexSet;
use std::collections::BTreeMap;
use std::fmt;
use std::io::Error;

#[derive(Clone)]
pub(crate) struct Prepared {
    pub(crate) completion: Completion,
    pub(crate) chat: ChatOperation,
    pub(crate) shared: Arc<AnthropicRuntime>,
    pub(crate) index: usize,
}
impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bedrock")
            .field("completion", &self.completion)
            .finish_non_exhaustive()
    }
}
#[derive(thiserror::Error)]
#[error("invalid Bedrock data")]
struct Invalid<E>(#[source] E);
impl<E> fmt::Debug for Invalid<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Invalid Bedrock data")
    }
}

pub(super) fn rejected<E: Cause + Send + Sync + 'static>(error: E) -> OperationError {
    let source = serde_json::Error::io(Error::other(Invalid(error)));
    OperationError::Parameters {
        source: ParameterError::Encode { source },
    }
}
pub(super) fn malformed<E: Cause + Send + Sync + 'static>(error: E) -> OperationError {
    let source = serde_json::Error::io(Error::other(Invalid(error)));
    OperationError::Decode {
        operation: "Bedrock chat",
        source,
    }
}

pub(super) fn classified<E: Cause + Send + Sync + 'static>(
    status: Option<u16>,
    error: E,
) -> OperationError {
    match status {
        Some(401) => OperationError::MissingApiKey,
        Some(408) => OperationError::Timeout,
        Some(_) | None => rejected(error),
    }
}
pub(super) fn unavailable() -> OperationError {
    OperationError::UnavailableAdapter {
        provider: "bedrock".to_owned(),
    }
}
fn unsupported() -> OperationError {
    OperationError::UnsupportedOperation {
        provider: "bedrock".to_owned(),
        operation: "non-chat".to_owned(),
    }
}
impl Adapter for BedrockChat {
    const NAME: &'static str = "bedrock";
    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let (chat, stream) = match request.kind() {
            RequestKind::Chat(chat) => (chat, false),
            RequestKind::Stream(chat) => (chat, true),
            RequestKind::Embedding(_) | RequestKind::Other => return Err(unsupported()),
        };
        let (shared, runtime, index) = deployment.bedrock()?;
        let mut input = parameters(chat, deployment, stream, *self)?;
        configure(shared, runtime, index, &mut input)?;
        let mut completion = resolve(input, runtime, catalog)?;
        if *self == Self::Nova {
            return nova::prepare(chat, deployment, &completion);
        }
        mapping::validate(&mut completion, runtime, index)?;
        let prepared = Prepared {
            completion,
            chat: chat.clone(),
            shared: deployment.anthropic.clone().ok_or_else(unavailable)?,
            index,
        };
        Ok(PreparedRequest::BedrockChat(BedrockChatPrepared(Box::new(
            prepared,
        ))))
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if *self == Self::Nova {
            return OpenAi.execute(client, prepared, deployment).await;
        }
        let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
            return Err(unsupported());
        };
        let (shared, runtime, index) = deployment.bedrock()?;
        if inner.index != index {
            return Err(unavailable());
        }
        let inputs = Inputs {
            runtime,
            index,
            chat: &inner.chat,
            call: &inner.completion,
            deployment,
        };
        let signed = wire::request(shared, &inputs).await?;
        let request = wire::http(signed.request, deployment.timeout)?;
        let call = inputs.call;
        let streaming = call.stream.0
            && !should_fake_stream(Some(&call.model), Some(call.stream.0), signed.fake);
        let mut upstream = request.send(client, streaming).await?;
        if let Upstream::Buffered(raw) = &mut upstream
            && raw.status < 400
        {
            let data = serde_json::from_slice(&request.http.body).map_err(rejected)?;
            raw.body = reply::decode(&inputs, shared, raw, data, signed.plan.as_deref())
                .boxed()
                .await?;
        }
        Ok(upstream)
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if *self == Self::Nova {
            return OpenAi.decode(prepared, upstream);
        }
        let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
            return Err(unsupported());
        };
        let result = match upstream {
            Upstream::Streaming(stream) => {
                let status = stream.response.status().as_u16();
                let headers = stream.response.headers().clone();
                let head = StreamHead {
                    status,
                    headers,
                    chunks: stream.body_stream(),
                };
                BedrockChatResult::Stream(frames::stream(inner, head)?)
            }
            Upstream::Buffered(reply) => {
                let body = success(reply)?.body;
                if inner.completion.stream.0 {
                    BedrockChatResult::Stream(frames::fake(inner, &body)?)
                } else {
                    BedrockChatResult::Complete(body)
                }
            }
            Upstream::Anthropic(_) => return Err(unsupported()),
        };
        Ok(OperationResult::BedrockChat(result))
    }
}

fn parameters(
    chat: &ChatOperation,
    deployment: &Deployment,
    stream: bool,
    provider: BedrockChat,
) -> Result<Call, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _global) = parameter_policy(&fields, deployment)?;
    let mut optional: ParamMap = convert(fields)?;
    let plan = BedrockPlanRequest {
        model: deployment.model.clone(),
        api_base: Some(deployment.api_base.clone()).filter(|value| !value.is_empty()),
        request_params: optional.clone(),
        additional_drop_params: policy.additional_drop_params,
        model_id: optional.get("model_id").map(convert).transpose()?.flatten(),
        aws_region_name: None,
        aws_bedrock_runtime_endpoint: None,
        settings: BedrockAwsSettings::default(),
        price_map: ParamMap::new(),
        converse_models: IndexSet::new(),
        request_metadata_owned: false,
    };
    let headers = merged_headers(&mut optional)?;
    let prompts = match optional.shift_remove("custom_prompt_dict") {
        None | Some(ParamValue::Null) => ParamMap::new(),
        Some(value) => convert(value)?,
    };
    #[rustfmt::skip]
    optional.retain(|name, value| {
        !matches!(value, ParamValue::Null)
            && !matches!(name.as_str(), "allowed_openai_params" | "additional_drop_params" | "drop_params" | "aws_bedrock_client")
            && !AUTHENTICATION_PARAMS.contains(&name.as_str()) && !plan.additional_drop_params.contains(name)
    });
    if stream {
        optional.insert("stream".to_owned(), ParamValue::Bool(true));
    }
    Ok(Call {
        plan,
        headers,
        prompts,
        api_key: deployment.api_key.clone(),
        optional,
        stream,
        provider,
    })
}

fn configure(
    shared: &AnthropicRuntime,
    runtime: &BedrockRuntime,
    index: usize,
    input: &mut Call,
) -> Result<(), OperationError> {
    input.plan.request_metadata_owned = runtime.policy.is_some();
    let endpoints = &runtime.endpoints;
    input.plan.settings = BedrockAwsSettings {
        aws_region_name: endpoints.aws_region_name.clone(),
        aws_region: endpoints.aws_region.clone(),
        session_region: endpoints.session_region.clone(),
        aws_bedrock_runtime_endpoint: endpoints.aws_bedrock_runtime_endpoint.clone(),
    };
    let deployments = &runtime.settings.deployments;
    let deployment = deployments.get(index).ok_or_else(unavailable)?;
    let region = &mut input.plan.aws_region_name;
    region.clone_from(&deployment.region_name);
    if input.prompts.is_empty() {
        input.prompts = convert(runtime.invoke.resolve(index).custom_prompt_dict)?;
    }
    selection::catalog_entries(shared, &mut input.plan)
}

fn merged_headers(optional: &mut ParamMap) -> Result<BTreeMap<String, String>, OperationError> {
    let mut headers = BTreeMap::new();
    for key in ["headers", "extra_headers"] {
        if let Some(value) = optional.shift_remove(key) {
            let supplied: Option<BTreeMap<String, String>> = convert(value)?;
            headers.extend(supplied.unwrap_or_default());
        }
    }
    Ok(headers)
}

fn resolve(
    input: Call,
    runtime: &BedrockRuntime,
    catalog: &CatalogCapabilities,
) -> Result<Completion, OperationError> {
    let mut plan = input.plan.clone();
    let mut completion = compose(input, &runtime.globals, catalog).map_err(rejected)?;
    if completion.route == BedrockRoute::ConverseLike {
        plan.model.clone_from(&completion.model);
        let (route, target) = runtime_route(&plan).map_err(rejected)?;
        completion.tag = selection::select(&plan.model, route, catalog).map_err(rejected)?;
        completion.target = Some(target);
    }
    for key in ["metadata", "litellm_metadata", "aws_bedrock_project_id"] {
        if let Some(value) = completion.optional.shift_remove(key) {
            completion.metadata.insert(key.to_owned(), value);
        }
    }
    Ok(completion)
}
