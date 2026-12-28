pub(crate) mod config_params;
mod converse;
mod credentials;
mod environment;
pub mod frames;
use futures_util::stream::BoxStream;
pub mod gateway;
pub mod legacy;
mod mapping;
mod nova;
pub(crate) mod platform;
pub(crate) mod reply;
mod request;
pub mod runtime;
pub(crate) mod selection;
mod simulation;
pub(crate) mod tests;
pub(crate) mod transform;
mod urls;
pub(crate) mod wire;

use crate::bedrock_dispatch_contract::{
    BedrockDispatchError, BedrockOperation, BedrockPlanRequest, BedrockPrepared, dispatch,
};
use betterlite_bedrock::aws_endpoints::live_reads::AwsEnvironment;
use betterlite_bedrock::claude_platform::error::NativeHeaderError;
use betterlite_bedrock::claude_platform::native::{
    NativeHeaders, NativeHeadersRequest, validate_environment,
};
use betterlite_bedrock::mantle_inputs::error::MantleInputError;
use betterlite_bedrock::mantle_settings::chat::MantleChatConfig;
use betterlite_bedrock::mantle_settings::messages::MantleMessagesConfig;
use betterlite_bedrock::messages::config::MessagesConfig;
use betterlite_bedrock::model_routes::{self, BedrockRoute, ParamMap, has_route_prefix};
use betterlite_bedrock::nova_chat::direct::DEFAULT_API_BASE;
use betterlite_config::sections::{bedrock_mantle_inputs, bedrock_nova_chat};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_context::bedrock_config_selection::messages::{
    BedrockMessagesConfigTag as NativeTag, ExplicitRoute, select_bedrock_messages_config,
};
use betterlite_context::chat_config_selection::selection::ChatConfigError;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BedrockChatRequest;
pub type Frames = BoxStream<'static, Result<Vec<u8>, Box<gateway::stream_failure::StreamFailure>>>;

pub enum BedrockChatResult {
    Stream(Frames),
    Complete(Vec<u8>),
}
#[derive(Clone, Debug)]
pub struct BedrockChatPrepared(pub(crate) Box<gateway::Prepared>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BedrockChat {
    #[default]
    Runtime,
    Mantle,
    Nova,
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(transparent)]
    Plan(#[from] BedrockDispatchError),
    #[error(transparent)]
    Config(#[from] ChatConfigError),
    #[error(transparent)]
    Mantle(#[from] MantleInputError),
    #[error("Bedrock config unavailable")]
    Selection,
    #[error("invalid Bedrock config")]
    Invalid(#[from] serde_json::Error),
}

#[derive(Clone, Default)]
pub struct Call {
    pub provider: BedrockChat,
    pub plan: BedrockPlanRequest,
    pub api_key: Option<SecretString>,
    pub headers: BTreeMap<String, String>,
    pub prompts: ParamMap,
    pub optional: ParamMap,
    pub metadata: ParamMap,
    pub stream: bool,
    pub aws_environment: Option<AwsEnvironment>,
}
#[derive(Default)]
pub struct Globals {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub nova: bedrock_nova_chat::Settings,
    pub mantle: bedrock_mantle_inputs::Settings,
    pub headers: BTreeMap<String, String>,
    pub prompts: ParamMap,
}

// A bool in the completion record; the newtype keeps clippy's struct_excessive_bools off the three switches
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct CompletionFlag(pub bool);

#[derive(Clone)]
pub struct Completion {
    pub model: String,
    pub route: BedrockRoute,
    pub tag: Tag,
    // ConverseLike keeps the first selection for parameters when the stripped model selects another HTTP adapter.
    pub mapping_tag: Tag,
    pub native: Option<NativeValidation>,
    pub shared_session: CompletionFlag,
    pub explicit_config: CompletionFlag,
    pub headers: BTreeMap<String, String>,
    pub prompts: ParamMap,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub optional: ParamMap,
    pub metadata: ParamMap,
    // json_mode and extra_body are popped from the provider options before the body transform, as the handler does.
    pub json_mode: Option<bool>,
    pub extra_body: Option<ParamMap>,
    pub stream: CompletionFlag,
    pub target: Option<BedrockPrepared>,
    pub price_map: ParamMap,
}

impl fmt::Debug for Completion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completion")
            .field("route", &self.route)
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

pub fn compose(
    mut input: Call,
    globals: &Globals,
    catalog: &CatalogCapabilities,
) -> Result<Completion, DispatchError> {
    let (route, tag, target) = match input.provider {
        BedrockChat::Mantle => {
            mantle(&mut input, globals)?;
            (BedrockRoute::Mantle, Tag::Mantle, None)
        }
        BedrockChat::Nova => {
            nova(&mut input, globals);
            (BedrockRoute::Invoke, Tag::Nova, None)
        }
        BedrockChat::Runtime => {
            let (route, prepared) = runtime_route(&input.plan)?;
            let tag = selection::select(&input.plan.model, route, catalog)?;
            (route, tag, Some(prepared))
        }
    };
    if route == BedrockRoute::Converse && input.prompts.is_empty() {
        input.prompts.clone_from(&globals.prompts);
    }
    Ok(Completion {
        model: model_name(route, &input.plan),
        route,
        tag,
        mapping_tag: tag,
        native: None,
        target,
        price_map: input.plan.price_map,
        shared_session: CompletionFlag(
            input.provider == BedrockChat::Mantle || route == BedrockRoute::ClaudePlatform,
        ),
        explicit_config: CompletionFlag(route == BedrockRoute::ClaudePlatform),
        headers: input.headers,
        prompts: input.prompts,
        api_base: input.plan.api_base,
        api_key: input.api_key,
        optional: input.optional,
        metadata: input.metadata,
        json_mode: None,
        extra_body: None,
        stream: CompletionFlag(input.stream),
    })
}

fn runtime_route(
    plan: &BedrockPlanRequest,
) -> Result<(BedrockRoute, BedrockPrepared), DispatchError> {
    let prepared = dispatch(&BedrockOperation::Plan(Box::new(plan.clone())))?;
    let route = match &prepared {
        BedrockPrepared::Invoke { .. } => BedrockRoute::Invoke,
        BedrockPrepared::Routed { operation, .. } => *operation,
    };
    Ok((route, prepared))
}

fn model_name(route: BedrockRoute, plan: &BedrockPlanRequest) -> String {
    match route {
        BedrockRoute::ClaudePlatform => model_routes::get_claude_platform_model(&plan.model),
        BedrockRoute::Converse => model_routes::without_bedrock_route_prefix(&plan.model),
        BedrockRoute::ConverseLike => plan.model.replace("converse_like/", ""),
        BedrockRoute::Invoke
        | BedrockRoute::Agent
        | BedrockRoute::Agentcore
        | BedrockRoute::AsyncInvoke
        | BedrockRoute::Openai
        | BedrockRoute::Mantle
        | BedrockRoute::ChatCompletions => plan.model.clone(),
    }
}

fn mantle(input: &mut Call, globals: &Globals) -> Result<(), DispatchError> {
    urls::mantle_endpoint(input, globals)?;
    if input.api_key.is_none() {
        input.api_key.clone_from(&globals.api_key);
    }
    if input.headers.is_empty() {
        input.headers.clone_from(&globals.headers);
    }
    let defaults = MantleChatConfig::new(None).get_config();
    for (name, value) in serde_json::from_slice::<ParamMap>(&serde_json::to_vec(&defaults)?)? {
        input.optional.entry(name).or_insert(value);
    }
    Ok(())
}
fn nova(input: &mut Call, globals: &Globals) {
    input.plan.api_base = input
        .plan
        .api_base
        .take()
        .or_else(|| globals.api_base.clone())
        .or_else(|| globals.nova.api_base_environment.clone())
        .or_else(|| Some(DEFAULT_API_BASE.to_owned()));
    // a staged call read AMAZON_NOVA_API_KEY live, so the copy taken at load never stands in for it
    let loaded = if input.aws_environment.is_some() {
        None
    } else {
        globals.nova.api_key_environment.clone()
    };
    input.api_key = input
        .api_key
        .take()
        .or_else(|| globals.nova.amazon_nova_api_key.clone())
        .or(loaded)
        .or_else(|| globals.api_key.clone());
    input.headers.clear();
}

pub type NativeValidation =
    fn(&NativeHeadersRequest<'_>) -> Result<NativeHeaders, NativeHeaderError>;

pub enum NativeAdapter {
    ClaudePlatform(NativeValidation),
    Mantle(MantleMessagesConfig),
    Claude(MessagesConfig),
}
pub struct Messages {
    pub tag: NativeTag,
    pub adapter: NativeAdapter,
}
pub fn messages(model: &str) -> Result<Option<Messages>, DispatchError> {
    let prefixes = [
        (
            model_routes::CLAUDE_PLATFORM_PREFIX,
            ExplicitRoute::ClaudePlatform,
        ),
        (model_routes::CONVERSE_PREFIX, ExplicitRoute::Converse),
        (model_routes::MANTLE_PREFIX, ExplicitRoute::Mantle),
    ];
    let explicit: Vec<_> = prefixes
        .into_iter()
        .filter_map(|(prefix, route)| has_route_prefix(model, prefix).then_some(route))
        .collect();
    let Some(tag) = select_bedrock_messages_config(model, &explicit) else {
        return Ok(None);
    };
    let adapter = match tag {
        NativeTag::ClaudePlatform => NativeAdapter::ClaudePlatform(validate_environment),
        NativeTag::Mantle => NativeAdapter::Mantle(
            MantleMessagesConfig::new(&Object::new(), None)
                .map_err(|_source| DispatchError::Selection)?,
        ),
        NativeTag::AnthropicClaude => NativeAdapter::Claude(MessagesConfig),
    };
    Ok(Some(Messages { tag, adapter }))
}
