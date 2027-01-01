use std::io::Error as IoError;

use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use chrono::Utc;
use futures_executor::block_on;
use serde_json::Error as JsonError;
use uuid::Uuid;

use crate::agent_platform_dispatch::context::headers_or_global;
use crate::anthropic_dispatch::gateway::logging as call_logging;
use crate::anthropic_dispatch::gateway::logging::TracingSink;
use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::hosted_platform_dispatch::chat;
use crate::hosted_platform_dispatch::context::{
    DispatchContext, DispatchSettings, first_nonempty, first_secret,
};
use crate::hosted_platform_dispatch::error::DispatchError;
use crate::hosted_platform_dispatch::handler::{ChatCompletionHandler, HandlerError};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::params;
use super::{HostedPlatform, unsupported};

// the capture handler B10230's arms run their resolution through
struct Capture;

impl ChatCompletionHandler for Capture {
    type Reply = CompletionCall;

    fn complete(&self, call: &CompletionCall) -> Result<CompletionCall, HandlerError> {
        Ok(call.clone())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Input<'call> {
    pub(super) models: &'call ModelCatalog,
    pub(super) optional: &'call Object,
    pub(super) messages: &'call [Message],
    pub(super) headers: Option<&'call Headers>,
    pub(super) stream: bool,
}

pub(super) fn completion_call(
    platform: HostedPlatform,
    deployment: &Deployment,
    runtime: &RegionalRuntime,
    input: Input<'_>,
) -> Result<CompletionCall, OperationError> {
    let empty = Object::new();
    let context = DispatchContext {
        acompletion: true,
        api_base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        api_key: deployment.api_key.as_ref(),
        custom_llm_provider: platform.endpoint().slug,
        groq_config: &empty,
        headers: input.headers,
        litellm_params: &empty,
        messages: input.messages,
        model: &deployment.model,
        optional_params: input.optional,
        provider_config: Some(tag(platform)),
        stream: Some(input.stream),
        timeout: Some(deployment.timeout),
        settings: DispatchSettings::from(&runtime.hosted.keys),
    };
    match platform {
        HostedPlatform::Perplexity | HostedPlatform::NvidiaNim => {
            Ok(direct(platform, &context, deployment))
        }
        HostedPlatform::FireworksAi
        | HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Cloudflare => {
            through_handler(platform, &context, runtime, deployment, input.models)
        }
    }
}

// perplexity and nvidia_nim are _complete_custom_openai calls: the deployment's base and key, then litellm's.
fn direct(
    platform: HostedPlatform,
    context: &DispatchContext<'_>,
    deployment: &Deployment,
) -> CompletionCall {
    let mut call = CompletionCall::from_context(context);
    call.api_base = Some(
        first_nonempty([
            Some(deployment.api_base.as_str()),
            context.settings.api_base,
        ])
        .unwrap_or_else(|| String::from(platform.endpoint().base.unwrap_or_default())),
    );
    call.api_key = first_secret([deployment.api_key.as_ref(), context.settings.api_key]);
    call.headers = headers_or_global(call.headers.take(), context.settings.headers);
    call.provider_config = None;
    call
}

const fn tag(platform: HostedPlatform) -> ChatConfigTag {
    match platform {
        HostedPlatform::FireworksAi => ChatConfigTag::FireworksAi,
        HostedPlatform::TogetherAi => ChatConfigTag::TogetherAiChat,
        HostedPlatform::Groq => ChatConfigTag::GroqChat,
        HostedPlatform::Cloudflare => ChatConfigTag::CloudflareChat,
        HostedPlatform::Perplexity => ChatConfigTag::PerplexityChat,
        HostedPlatform::NvidiaNim => ChatConfigTag::NvidiaNim,
    }
}

// A failure before the handler answers is the error the dispatch already classified.
pub(super) fn dispatch_error(error: DispatchError) -> OperationError {
    match error {
        DispatchError::Handler(HandlerError::Upstream { status_code }) => {
            params::provider_error(status_code, String::new())
        }
        DispatchError::Handler(HandlerError::EmptyReply) => {
            params::provider_error(500, String::from("the provider reply holds no choice"))
        }
        DispatchError::Encode { source } => OperationError::Encode { source },
        DispatchError::Cloudflare(_)
        | DispatchError::PerplexityEmbedding(_)
        | DispatchError::PerplexityResponses(_)
        | DispatchError::PerplexitySearch(_)
        | DispatchError::Decisions(_) => params::provider_error(500, error.to_string()),
    }
}

fn through_handler(
    platform: HostedPlatform,
    context: &DispatchContext<'_>,
    runtime: &RegionalRuntime,
    deployment: &Deployment,
    mut capabilities: &ModelCatalog,
) -> Result<CompletionCall, OperationError> {
    let (mut state, env) = call_logging::state(
        &TracingSink,
        &runtime.redactor,
        &deployment.model,
        &Uuid::new_v4().to_string(),
        Utc::now().fixed_offset(),
    )
    .map_err(|source| OperationError::Encode {
        source: JsonError::io(IoError::other(source.to_string())),
    })?;
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let Some(reply) = block_on(chat::dispatch(
        tag(platform),
        context,
        &mut capabilities,
        &Capture,
        &mut log,
    )) else {
        return Err(unsupported(platform));
    };
    reply.map_err(dispatch_error)
}
