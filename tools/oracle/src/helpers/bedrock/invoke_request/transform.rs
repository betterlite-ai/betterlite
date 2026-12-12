use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::sync::Mutex;

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::option_primitives::OptionDefaults;
use betterlite_bedrock::aws_endpoints::provider::{
    BedrockInvokeProvider as Provider, invoke_provider,
};
use betterlite_bedrock::claude_invoke::request::{ClaudeInvokeRequest, TransformSources};
use betterlite_bedrock::converse_request::{ConverseMessageSettings, ConverseSettings};
use betterlite_bedrock::invoke_request::Call;
use betterlite_bedrock::invoke_request::defaults::CohereDefaults;
use betterlite_bedrock::invoke_request::error::{InvokeError, PreparationError};
use betterlite_bedrock::invoke_request::families::{Defaults, Families};
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_config::sections::bedrock_legacy_models::families::{AnthropicValues, Resolved};
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::bedrock_images::remote::RemoteImage;
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::{Hub, builtin_entries};
use chrono::{TimeZone as _, Utc};
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use super::failure;
use super::fixture::{Fixture, NoHfTransport, NoLookup};
use super::input::{Classic, Request, Transform};
use super::stubs::{NoFileBlocks, Refusing, RefusingFetcher, remote};

const CLAUDE_TWO_MAX_TOKENS: i64 = 4096;

pub(super) fn transform_case(case: &Transform) -> HelperResult {
    let fixture = Fixture::load(&ParamMap::new()).map_err(failure)?;
    let media = remote()?;
    let prompts = PromptFactory {
        cache: Mutex::new(builtin_entries()),
        hub: Hub::Unreachable,
    };
    let classic = resolved(&case.classic);
    let mut cohere = CohereDefaults::default();
    for values in &case.cohere_defaults {
        cohere.update(values).map_err(failure)?;
    }
    let now = Utc
        .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
        .single()
        .ok_or_else(|| failure("the fixed clock is invalid"))?;
    let defaults = Defaults {
        classic: &classic,
        cohere: &cohere,
        prompts: &prompts,
        now,
    };
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failure)?;
    let mut results = Vec::with_capacity(case.requests.len());
    for request in &case.requests {
        results.push(request_case(
            &runtime, &fixture, &media, &defaults, request,
        )?);
    }
    Ok(json!({"requests": results}))
}

// Each request reports the body and the call state the family transform received and could mutate.
fn request_case(
    runtime: &Runtime,
    fixture: &Fixture,
    media: &RemoteImage<Refusing>,
    defaults: &Defaults<'_>,
    request: &Request,
) -> Result<Value, Box<HelperError>> {
    let mut call = Call {
        model: request.model.clone(),
        messages: request.messages.clone(),
        optional_params: request.optional_params.clone(),
        litellm_params: request.litellm_params.clone(),
        headers: request.headers.clone(),
    };
    let assembled = runtime
        .block_on(assemble(fixture, media, defaults, &mut call))
        .map_err(|error| invoke_failure(&error))?;
    let delegated = matches!(
        invoke_provider(&call.model),
        Some(Provider::Anthropic | Provider::Nova | Provider::Twelvelabs | Provider::Openai)
    );
    let state = serde_json::to_value(&call).map_err(failure)?;
    let body = serde_json::to_value(assembled).map_err(failure)?;
    let delegated_state = delegated.then(|| state.clone());
    Ok(json!({
        "body": body,
        "call": state,
        "delegated": delegated_state,
    }))
}

async fn assemble(
    fixture: &Fixture,
    media: &RemoteImage<Refusing>,
    defaults: &Defaults<'_>,
    call: &mut Call,
) -> Result<Object, InvokeError<Infallible>> {
    let mut keys = ModelCostKeys::default();
    let dynamic = NoDynamicMetadata;
    let resolution = fixture.resolution();
    let catalogs = fixture.catalogs();
    let mut environment = fixture.capability_environment(&resolution, &mut keys, &dynamic);
    let blocks = NoFileBlocks;
    let fetcher = RefusingFetcher;
    let new_id: fn() -> String = || "generated".to_owned();
    let deps = prompt_deps(&fetcher, &blocks, &new_id);
    let option_defaults = OptionDefaults::default();
    let claude = claude_request(fixture, &option_defaults);
    let sources = transform_sources(fixture, &mut environment, &catalogs, &deps);
    let chat_messages: Vec<ChatMessage> = Vec::new();
    let chat_options = Object::new();
    let chat_environment = BTreeMap::<String, String>::new();
    let downloads = RefuseDownloads;
    let openai = openai_content(&chat_messages, &chat_options, &chat_environment, &downloads);
    let model_cost = ParamMap::new();
    let mut families = Families {
        claude: &claude,
        sources,
        nova_settings: nova_settings(),
        model_cost: &model_cost,
        remote: media,
        openai: &openai,
    };
    families.transform_request(call, defaults).await
}

type FixtureSources<'context, 'environment> = TransformSources<
    'context,
    'environment,
    NoDynamicMetadata,
    NoHfTransport,
    RefusingFetcher,
    NoFileBlocks,
    fn() -> String,
    NoLookup,
>;

fn prompt_deps<'deps>(
    fetcher: &'deps RefusingFetcher,
    blocks: &'deps NoFileBlocks,
    new_id: &'deps (fn() -> String),
) -> PromptDeps<'deps, RefusingFetcher, NoFileBlocks, fn() -> String> {
    PromptDeps {
        fetcher,
        blocks,
        new_id,
    }
}

fn transform_sources<'context, 'environment>(
    fixture: &'context Fixture,
    environment: &'context mut CapabilityEnvironment<
        'environment,
        NoDynamicMetadata,
        NoHfTransport,
    >,
    catalogs: &'context CatalogSources<'environment>,
    deps: &'context PromptDeps<'context, RefusingFetcher, NoFileBlocks, fn() -> String>,
) -> FixtureSources<'context, 'environment> {
    TransformSources {
        environment,
        catalogs,
        prompts: deps,
        matrix: &fixture.matrix,
        lookup: &fixture.lookup,
        packaged: fixture.packaged.as_ref(),
    }
}

fn claude_request<'request>(
    fixture: &'request Fixture,
    defaults: &'request OptionDefaults,
) -> ClaudeInvokeRequest<'request> {
    ClaudeInvokeRequest {
        model: "placeholder",
        messages: Vec::new(),
        optional_params: IndexMap::new(),
        litellm_params: IndexMap::new(),
        headers: AnthropicHeaders {
            values: IndexMap::new(),
        },
        defaults,
        catalog: &fixture.typed,
        default_chat_max_tokens: CLAUDE_TWO_MAX_TOKENS,
        modify_params: false,
        global_drop_params: false,
    }
}

fn openai_content<'request>(
    messages: &'request [ChatMessage],
    options: &'request Object,
    environment: &'request BTreeMap<String, String>,
    downloads: &'request RefuseDownloads,
) -> ChatContent<'request> {
    ChatContent {
        model: "placeholder",
        messages,
        optional_params: options,
        provider: Some("bedrock"),
        api_base: None,
        global_api_base: None,
        openai_system_messages_first: false,
        environment,
        downloads,
    }
}

fn nova_settings() -> ConverseSettings<'static> {
    ConverseSettings {
        global_drop: false,
        messages: ConverseMessageSettings {
            modify_params: false,
            neutralize_orphans: false,
        },
        request_metadata: None,
    }
}

fn resolved(classic: &Classic) -> Resolved {
    Resolved {
        ai21: classic.ai21.clone(),
        cohere: classic.cohere.clone(),
        llama: classic.llama.clone(),
        mistral: classic.mistral.clone(),
        titan: classic.titan.clone(),
        anthropic: AnthropicValues::default(),
    }
}

// The wire envelope keeps only the status of the unknown-provider BedrockError, as dispatch.py does.
fn invoke_failure<Failure>(error: &InvokeError<Failure>) -> Box<HelperError>
where
    Failure: StdError + Send + Sync + 'static,
{
    let status = match error {
        InvokeError::Preparation(PreparationError::Unknown(unknown)) => {
            Some(unknown.error.status_code)
        }
        InvokeError::Preparation(_)
        | InvokeError::Header(_)
        | InvokeError::Shape(_)
        | InvokeError::Claude(_)
        | InvokeError::Nova(_)
        | InvokeError::Openai(_)
        | InvokeError::Pegasus(_) => None,
    };
    Box::new(HelperError {
        class: "BedrockInvokeRequest".to_owned(),
        status,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}
