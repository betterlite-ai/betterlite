use super::NativeValidation;
use super::gateway::{classified, unavailable};
use super::transform::{Body, Environment, Inputs, claude};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::claude_invoke::request::ClaudeInvokeRequest;
use betterlite_bedrock::claude_platform::{WorkspaceSources, chat, native};
use betterlite_bedrock::claude_platform_inputs::{
    OVERRIDE_PARAMS_KEY, body::resolve_unsupported_override,
};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::anthropic_invokes::file_blocks::RemoteFileBlocks;
use std::collections::BTreeMap;

async fn chat_request<'call, 'env>(
    input: &Inputs<'_>,
    template: ClaudeInvokeRequest<'call>,
    env: &mut Environment<'env>,
    catalogs: &CatalogSources<'env>,
) -> Result<chat::ChatRequest<'call>, OperationError> {
    let workspace = workspace(input)?;
    let request = chat::ChatHeadersRequest {
        model: template.model,
        messages: &template.messages,
        optional_params: &template.optional_params,
        caller_headers: &template.headers.values,
        api_key: input.call.api_key.as_ref(),
        workspace,
    };
    let headers = chat::validate_environment(
        &request,
        &mut chat::HeaderSources {
            environment: env,
            catalogs,
        },
    )
    .await
    .map_err(|error| classified(error.status_code(), error))?;
    Ok(chat::ChatRequest {
        model: template.model,
        messages: template.messages,
        optional_params: template.optional_params,
        litellm_params: template.litellm_params,
        headers,
        defaults: template.defaults,
        catalog: template.catalog,
        default_chat_max_tokens: template.default_chat_max_tokens,
        modify_params: template.modify_params,
        global_drop_params: template.global_drop_params,
    })
}

fn workspace<'call>(input: &Inputs<'call>) -> Result<WorkspaceSources<'call>, OperationError> {
    let platform = &input.runtime.platform;
    Ok(WorkspaceSources {
        deployment: platform
            .deployments
            .get(input.index)
            .ok_or_else(unavailable)?,
        global: &platform.litellm_settings,
        environment: &platform.environment,
    })
}

fn platform_template<'call>(
    input: &'call Inputs<'_>,
    shared: &'call AnthropicRuntime,
) -> Result<ClaudeInvokeRequest<'call>, OperationError> {
    let mut template = claude(input, shared)?;
    if template.optional_params.contains_key(OVERRIDE_PARAMS_KEY) {
        return Ok(template);
    }
    let platform = &input.runtime.platform;
    let configured = platform
        .deployments
        .get(input.index)
        .and_then(|entry| entry.unsupported_params.as_ref())
        .or(platform.litellm_settings.unsupported_params.as_ref());
    if let Some(names) = resolve_unsupported_override(configured, None, true).names {
        template
            .litellm_params
            .insert(OVERRIDE_PARAMS_KEY.to_owned(), convert(names)?);
    }
    Ok(template)
}

async fn native_request(
    input: &Inputs<'_>,
    template: ClaudeInvokeRequest<'_>,
    validate_headers: NativeValidation,
    sources: &mut native::PlatformSources<'_, '_, NoDynamicMetadata, NoHfConfig>,
) -> Result<(native::NativePrepared, BTreeMap<String, String>), OperationError> {
    let request = native::NativeRequest {
        model: template.model,
        messages: convert(template.messages)?,
        optional_params: convert(template.optional_params)?,
        litellm_params: template.litellm_params,
    };
    let headers = validate_headers(&native::NativeHeadersRequest {
        model: request.model,
        caller_headers: &template.headers.values,
        messages: &request.messages,
        optional_params: &request.optional_params,
        litellm_params: &request.litellm_params,
        api_key: input.call.api_key.as_ref(),
        api_base: input.call.api_base.as_deref(),
        workspace: workspace(input)?,
    })
    .map_err(|error| classified(error.status_code(), error))?;
    let prepared = native::transform_request(&request, sources)
        .await
        .map_err(|error| classified(error.status_code(), error))?;
    Ok((prepared, headers.headers.into_iter().collect()))
}

pub(super) async fn platform<'env>(
    input: &Inputs<'_>,
    shared: &AnthropicRuntime,
    env: &mut Environment<'env>,
    catalogs: &CatalogSources<'env>,
    fake_stream: bool,
) -> Result<Body, OperationError> {
    let template = platform_template(input, shared)?;
    let (data, headers, warnings, json_mode) = if let Some(validate) = input.call.native {
        let mut sources = native::PlatformSources {
            environment: env,
            catalogs,
            budgets: &shared.budgets,
        };
        let (result, headers) = native_request(input, template, validate, &mut sources).await?;
        (convert(result.body)?, headers, result.warnings, None)
    } else {
        let request = chat_request(input, template, env, catalogs).await?;
        let fetcher = &shared.fetcher;
        let prompts = PromptDeps {
            fetcher,
            blocks: &RemoteFileBlocks { fetcher },
            new_id: &|| (input.runtime.sources.clock.next_id)().to_string(),
        };
        let mut sources = chat::ChatSources {
            environment: env,
            catalogs,
            prompts: &prompts,
        };
        let chat::ChatPrepared { prepared, warnings } =
            chat::transform_request(&request, &mut sources)
                .await
                .map_err(|error| classified(error.status_code(), error))?;
        let mut headers = input.call.headers.clone();
        headers.extend(prepared.headers.values);
        (prepared.body, headers, warnings, input.call.json_mode)
    };
    Ok(Body {
        data,
        headers,
        json_mode,
        fake_stream,
        warnings,
    })
}
