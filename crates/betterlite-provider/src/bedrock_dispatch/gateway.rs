use super::runtime::BedrockRuntime;
use super::transform::Inputs;
use super::{BedrockChat, BedrockChatPrepared, BedrockChatResult, Call, Completion, compose};
use super::{reply, wire};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::bedrock_dispatch_contract::{BedrockAwsSettings, BedrockPlanRequest};
use crate::compatible_providers::Compatible;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind,
};
use crate::prepared::body::{chat_request_fields, convert, parameter_policy};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexSet;
use std::collections::BTreeMap;
use std::fmt;
use std::io::Error;

const NOVA: Compatible = Compatible {
    provider: ProviderId::AmazonNova,
};

#[derive(Clone)]
pub(crate) struct Prepared {
    pub(crate) completion: Completion,
    pub(crate) chat: ChatOperation,
    pub(crate) index: usize,
}
impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bedrock")
            .field("completion", &self.completion)
            .finish_non_exhaustive()
    }
}
pub(super) fn rejected<E>(_: E) -> OperationError {
    OperationError::Encode {
        source: serde_json::Error::io(Error::other("Bedrock request preparation failed")),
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
        let completion =
            compose(input, &runtime.globals, catalog).map_err(|error| OperationError::Encode {
                source: serde_json::Error::io(Error::other(error)),
            })?;
        if *self == Self::Nova {
            let mut effective = deployment.clone();
            effective.api_key = completion.api_key;
            effective.api_base = completion.api_base.unwrap_or_default();
            return NOVA.prepare(request, &effective, catalog);
        }
        let prepared = Prepared {
            completion,
            chat: chat.clone(),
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
            return NOVA.execute(client, prepared, deployment).await;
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
            drop: deployment.global_drop_params,
        };
        let signed = wire::request(shared, &inputs).await?;
        let request = wire::http(signed, deployment.timeout)?;
        request.send(client, inner.completion.stream.0).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if *self == Self::Nova {
            return NOVA.decode(prepared, upstream);
        }
        let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
            return Err(unsupported());
        };
        match upstream {
            Upstream::Streaming(stream)
                if matches!(
                    inner.completion.tag,
                    Tag::OpenAi | Tag::RuntimeChatCompletions
                ) =>
            {
                Ok(OperationResult::BedrockChat(BedrockChatResult(
                    reply::frames(stream.body_stream()),
                )))
            }
            Upstream::Streaming(stream) => Ok(OperationResult::Stream(Box::new(stream))),
            Upstream::Buffered(reply) => {
                let response = reply::buffered(inner, reply)?;
                let result = response.for_client(inner.chat.request.model.as_deref());
                Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
                    result,
                ))))
            }
            Upstream::Anthropic(_) => Err(unsupported()),
        }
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
        model_id: None,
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

fn catalog_entries(
    runtime: &AnthropicRuntime,
    plan: &mut BedrockPlanRequest,
) -> Result<(), OperationError> {
    let base = get_bedrock_base_model(&plan.model);
    for model in [&base, &plan.model] {
        for key in [
            model.clone(),
            format!("bedrock/{model}"),
            format!("bedrock/converse/{model}"),
        ] {
            let Some(raw) = runtime.map.entries.get(&key) else {
                continue;
            };
            let value: ParamValue = serde_json::from_str(raw.get()).map_err(rejected)?;
            if let ParamValue::Mapping(fields) = &value
                && matches!(fields.get("litellm_provider"), Some(ParamValue::Text(provider)) if provider == "bedrock_converse")
            {
                plan.converse_models.insert(model.clone());
            }
            plan.price_map.insert(key, value);
        }
    }
    Ok(())
}
fn configure(
    shared: &AnthropicRuntime,
    runtime: &BedrockRuntime,
    index: usize,
    input: &mut Call,
) -> Result<(), OperationError> {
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
    catalog_entries(shared, &mut input.plan)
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
