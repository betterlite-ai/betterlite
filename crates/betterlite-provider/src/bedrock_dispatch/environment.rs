use super::Completion;
use super::gateway::rejected;
use super::runtime::BedrockRuntime;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::{
    chat_request_fields, convert, drop_nested_paths, listed_parameters, parameter_policy,
};
use crate::prepared::deployment::Deployment;
use betterlite_bedrock::{
    invoke_primitives::config::Params,
    invoke_primitives::environment::validate_environment,
    mantle_chat::environment::chat_headers,
    mantle_settings::chat::MantleChatConfig,
    model_routes::{ParamMap, ParamValue},
    openai_invoke::{
        Surface,
        auth::{self, HeaderInput},
    },
    request_policy::{Params as Metadata, RequestValue},
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use serde_json::value::to_raw_value;

fn metadata(values: &ParamMap) -> Metadata {
    values
        .iter()
        .filter_map(|(name, value)| {
            let field = match value {
                ParamValue::Text(text) => RequestValue::Text(text.clone()),
                ParamValue::Mapping(fields) => RequestValue::Mapping(metadata(fields)),
                ParamValue::Bool(_)
                | ParamValue::Number(_)
                | ParamValue::Null
                | ParamValue::List(_) => return None,
            };
            Some((name.clone(), field))
        })
        .collect()
}

fn guardrail(call: &mut Completion) -> Result<Params, OperationError> {
    let mut raw = Params::new();
    if !matches!(
        call.tag,
        Tag::Converse
            | Tag::ClaudePlatform
            | Tag::AgentCore
            | Tag::OpenAi
            | Tag::RuntimeChatCompletions
    ) && let Some(config) = call.optional.shift_remove("guardrailConfig")
    {
        raw.insert(
            "guardrailConfig".to_owned(),
            to_raw_value(&config).map_err(rejected)?,
        );
    }
    Ok(raw)
}

// Dedicated Converse handles metadata in its request body.
pub(super) fn validate(
    call: &mut Completion,
    runtime: &BedrockRuntime,
    index: usize,
) -> Result<(), OperationError> {
    let policy = runtime.policy.as_ref();
    let fields = metadata(&call.metadata);
    let headers = convert(&call.headers)?;
    if call.tag == Tag::Mantle && call.target.is_none() {
        let project: Option<String> = call
            .metadata
            .get("aws_bedrock_project_id")
            .map(convert)
            .transpose()?;
        call.headers = MantleChatConfig::new(None).validate_environment(
            call.api_key.as_ref(),
            &call.headers,
            project.as_deref(),
        );
        return Ok(());
    }
    let mut raw = guardrail(call)?;
    #[rustfmt::skip]
    let merged=match call.tag{
        Tag::OpenAi|Tag::RuntimeChatCompletions=>{
            let surface=if call.tag==Tag::OpenAi{Surface::Invoke}else{Surface::Runtime};
            let input=HeaderInput{headers:&headers,api_key:call.api_key.as_ref(),configured_bearer:runtime.settings.deployments.get(index).and_then(|aws|aws.bearer_token.as_ref()),policy,litellm_params:&fields};
            auth::validate_environment(surface,&input).map_err(rejected)?
        }
        Tag::Converse|Tag::ClaudePlatform|Tag::AgentCore=>return Ok(()),
        Tag::Mantle=>chat_headers(&headers,&mut raw,&fields,policy).map_err(rejected)?,
        Tag::Titan|Tag::Anthropic|Tag::AnthropicClaude|Tag::Llama|Tag::Ai21|Tag::Cohere|Tag::Mistral|Tag::TwelveLabs|Tag::Qwen3|Tag::Qwen2|Tag::Nova|Tag::Invoke|Tag::InvokeAgent|Tag::DeepSeekR1|Tag::Moonshot=>
            validate_environment(&headers,&mut raw,&fields,policy).map_err(rejected)?,
    };
    call.headers = merged.into_iter().collect();
    Ok(())
}

// AgentCore declares no supported OpenAI parameters.
pub(super) fn agentcore(
    call: &mut Completion,
    chat: &ChatOperation,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _) = parameter_policy(&fields, deployment)?;
    let listed = listed_parameters(&fields, &[], &call.model, deployment)?;
    call.optional
        .retain(|name, _| !listed.dropped_fields.contains(name));
    for name in ["fake_stream", "json_mode"] {
        call.optional.shift_remove(name);
    }
    drop_nested_paths(&mut call.optional, &policy.additional_drop_params)?;
    // The HTTP composition merges extra_body over the transformed AgentCore payload before signing.
    let mut extra: Option<ParamMap> = match call.optional.shift_remove("extra_body") {
        None => None,
        Some(value) => Some(convert(value)?),
    };
    if let Some(retained) = &mut extra {
        retained.retain(|name, _| !listed.dropped_fields.contains(name));
    }
    call.extra_body = extra;
    Ok(())
}
