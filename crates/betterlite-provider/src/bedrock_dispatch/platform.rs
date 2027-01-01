use super::gateway::{classified, unavailable};
use super::runtime::BedrockRuntime;
use super::transform::{Body, Environment, Inputs, claude};
use super::{Completion, NativeValidation};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::body::convert;
use crate::provider::credentials::read_failure;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::claude_invoke::request::ClaudeInvokeRequest;
use betterlite_bedrock::claude_platform::{WorkspaceSources, chat, native};
use betterlite_bedrock::claude_platform_inputs::workspace::resolve_workspace_id;
use betterlite_bedrock::claude_platform_inputs::{
    OVERRIDE_PARAMS_KEY, body::resolve_unsupported_override,
};
use betterlite_config::sections::claude_platform_inputs::PlatformEnvironment;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::anthropic_invokes::file_blocks::RemoteFileBlocks;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

const AWS_WORKSPACE_ID: &str = "ANTHROPIC_AWS_WORKSPACE_ID";
const WORKSPACE_ID: &str = "ANTHROPIC_WORKSPACE_ID";
const AWS_API_KEY: &str = "ANTHROPIC_AWS_API_KEY";
const AWS_BASE_URL: &str = "ANTHROPIC_AWS_BASE_URL";
const AWS_API_BASE: &str = "ANTHROPIC_AWS_API_BASE";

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
        environment: input.platform,
    })
}

fn platform_template<'call>(
    input: &'call Inputs<'_>,
    shared: &'call AnthropicRuntime,
    catalog: &'call ModelCatalog,
) -> Result<ClaudeInvokeRequest<'call>, OperationError> {
    let mut template = claude(input, shared, catalog)?;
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
    let template = platform_template(input, shared, env.metadata.resolution.catalog)?;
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

// The Claude platform's get_secret_str reads for one call, each only where LiteLLM's `or` chain reaches it.
pub(crate) async fn live_platform_environment(
    secrets: &LiveSecrets,
    call: &Completion,
    runtime: &BedrockRuntime,
    index: usize,
) -> Result<PlatformEnvironment, OperationError> {
    let unread = PlatformEnvironment::default();
    if call.tag != Tag::ClaudePlatform && call.native.is_none() {
        return Ok(unread);
    }
    let platform = &runtime.platform;
    let deployment = platform.deployments.get(index).ok_or_else(unavailable)?;
    let global = &platform.litellm_settings;
    // an alias the call or the config sets, even one that fails to render, ends the chain before the environment
    let aliased = resolve_workspace_id(&call.optional, deployment, global, &unread);
    let (anthropic_aws_workspace_id, anthropic_workspace_id) = if matches!(aliased, Ok(None)) {
        either(secrets, AWS_WORKSPACE_ID, WORKSPACE_ID).await?
    } else {
        (None, None)
    };
    let mut environment = PlatformEnvironment {
        anthropic_aws_workspace_id,
        anthropic_workspace_id,
        anthropic_aws_base_url: None,
        anthropic_aws_api_base: None,
        anthropic_aws_api_key: None,
    };
    // validate_environment raises the missing workspace before its key read, and get_complete_url never runs
    let resolved = resolve_workspace_id(&call.optional, deployment, global, &environment);
    if matches!(resolved, Ok(None)) {
        return Ok(environment);
    }
    let (api_key, base_url, api_base) = connection(secrets, call, runtime).await?;
    environment.anthropic_aws_api_key = api_key;
    environment.anthropic_aws_base_url = base_url.map(|base| base.expose_secret().to_owned());
    environment.anthropic_aws_api_base = api_base.map(|base| base.expose_secret().to_owned());
    Ok(environment)
}

// `get_secret_str(first) or get_secret_str(second)`: the second name is read only past an unset or empty first answer
async fn either(
    secrets: &LiveSecrets,
    first: &str,
    second: &str,
) -> Result<(Option<SecretString>, Option<SecretString>), OperationError> {
    let primary = read(secrets, first).await?;
    if primary
        .as_ref()
        .is_some_and(|text| !text.expose_secret().is_empty())
    {
        return Ok((primary, None));
    }
    Ok((primary, read(secrets, second).await?))
}

// get_secret_str keeps an empty text and reads a boolean as unset; an error names the variable only
async fn read(secrets: &LiveSecrets, name: &str) -> Result<Option<SecretString>, OperationError> {
    let text = secrets.secret_if_text(name).await.map_err(|source| {
        read_failure(SecretTextError::Lookup {
            name: name.to_owned(),
            source,
        })
    })?;
    Ok(text.map(SecretString::from))
}

type Connection = (
    Option<SecretString>,
    Option<SecretString>,
    Option<SecretString>,
);

// the signing key past an empty call key, then get_complete_url's two bases past the call base and litellm.api_base
async fn connection(
    secrets: &LiveSecrets,
    call: &Completion,
    runtime: &BedrockRuntime,
) -> Result<Connection, OperationError> {
    let keyed = call
        .api_key
        .as_ref()
        .is_some_and(|key| !key.expose_secret().is_empty());
    let api_key = if keyed {
        None
    } else {
        read(secrets, AWS_API_KEY).await?
    };
    let based = [
        call.api_base.as_deref(),
        runtime.globals.api_base.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|base| !base.is_empty());
    let (base_url, api_base) = if based {
        (None, None)
    } else {
        either(secrets, AWS_BASE_URL, AWS_API_BASE).await?
    };
    Ok((api_key, base_url, api_base))
}
