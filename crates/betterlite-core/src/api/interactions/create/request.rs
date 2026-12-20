use crate::api::api_boundaries::ApiLimits;
use crate::api::interactions::utils::selection::InteractionsProvider;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_context::call_context::{CallContext, CallState};
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{ErrorClasses, Logging, Params};
use betterlite_http::interactions::create::CreateInteractionConfig;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::polling::host::FetchInteraction;
use betterlite_interactions::polling::registry::BackgroundPollRegistry;
use betterlite_interactions::types::config::GenerationConfig;
use betterlite_interactions::types::content::Content;
use betterlite_interactions::types::interaction::{InteractionInput, Turn, TurnContent};
use betterlite_interactions::types::json::Object;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_interactions::types::tools::Tool;
use betterlite_logging::logging_interactions::completion::{
    InteractionLoggingObject, InteractionLoggingState,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionContext;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use jiff::tz::TimeZone;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionStepKind {
    UserInput,
    ModelOutput,
}
impl InteractionStepKind {
    const fn role(self) -> &'static str {
        match self {
            Self::UserInput => "user",
            Self::ModelOutput => "assistant",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionStepContent {
    Text(String),
    Content(Content),
    ContentList(Vec<Content>),
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct InteractionStep {
    #[serde(rename = "type")]
    pub kind: InteractionStepKind,
    pub content: Option<InteractionStepContent>,
}
impl InteractionStep {
    fn turn(&self) -> Turn {
        Turn {
            role: Some(self.kind.role().to_owned()),
            content: self.content.as_ref().map(|content| match content {
                InteractionStepContent::Text(text) => TurnContent::Text(text.clone()),
                InteractionStepContent::Content(item) => TurnContent::Content(vec![item.clone()]),
                InteractionStepContent::ContentList(items) => TurnContent::Content(items.clone()),
            }),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionInputItem {
    Content(Content),
    Step(InteractionStep),
    Turn(Turn),
}
impl InteractionInputItem {
    fn turn(&self) -> Turn {
        match self {
            Self::Content(content) => content_turn(content),
            Self::Step(step) => step.turn(),
            Self::Turn(turn) => turn.clone(),
        }
    }
}
fn content_turn(content: &Content) -> Turn {
    Turn {
        role: Some(String::from("user")),
        content: Some(TurnContent::Content(vec![content.clone()])),
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionCreateInput {
    Text(String),
    Content(Content),
    Step(InteractionStep),
    Turn(Turn),
    List(Vec<InteractionInputItem>),
}
impl InteractionCreateInput {
    pub(crate) fn native_input(&self) -> InteractionInput {
        match self {
            Self::Text(text) => InteractionInput::Text(text.clone()),
            Self::Content(content) => InteractionInput::Content(content.clone()),
            Self::Step(step) => InteractionInput::Turn(step.turn()),
            Self::Turn(turn) => InteractionInput::Turn(turn.clone()),
            Self::List(items) => {
                if items
                    .iter()
                    .all(|item| matches!(item, InteractionInputItem::Content(_)))
                {
                    let contents = items
                        .iter()
                        .filter_map(|item| match item {
                            InteractionInputItem::Content(content) => Some(content.clone()),
                            InteractionInputItem::Step(_) | InteractionInputItem::Turn(_) => None,
                        })
                        .collect();
                    InteractionInput::ContentList(contents)
                } else {
                    InteractionInput::TurnList(
                        items.iter().map(InteractionInputItem::turn).collect(),
                    )
                }
            }
        }
    }
    pub(crate) const fn item_count(&self) -> usize {
        match self {
            Self::Text(_) | Self::Content(_) | Self::Step(_) | Self::Turn(_) => 1,
            Self::List(items) => items.len(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionEnvironment {
    Name(String),
    Config(Object),
}
#[derive(Clone, Debug, Default)]
pub struct InteractionEndpoint {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
}
pub trait InteractionCallContext {
    fn call_state(&self) -> Option<CallState>;
}
impl InteractionCallContext for () {
    fn call_state(&self) -> Option<CallState> {
        None
    }
}
impl InteractionCallContext for String {
    fn call_state(&self) -> Option<CallState> {
        None
    }
}
impl InteractionCallContext for CallState {
    fn call_state(&self) -> Option<CallState> {
        Some(*self)
    }
}
impl<Metadata, Client> InteractionCallContext for CallContext<'_, Metadata, Client> {
    fn call_state(&self) -> Option<CallState> {
        Some(*self.view().state)
    }
}
pub trait InteractionConfigLookup: Send + Sync {
    type Config: CreateInteractionConfig<Output = InteractionsApiResponse> + Send + Sync;
    fn config_for_call(
        &self,
        provider: InteractionsProvider,
        model: Option<&str>,
        call_state: Option<CallState>,
    ) -> Option<Arc<Self::Config>>;
}
pub type CreateProviderError<Lookup> =
    <<Lookup as InteractionConfigLookup>::Config as ErrorClasses>::Error;
pub struct InteractionCreateRequest<'request> {
    pub model: Option<&'request str>,
    pub agent: Option<&'request str>,
    pub input: Option<&'request InteractionCreateInput>,
    pub tools: Option<&'request [Tool]>,
    pub system_instruction: Option<&'request str>,
    pub generation_config: Option<&'request GenerationConfig>,
    pub stream: Option<bool>,
    pub store: Option<bool>,
    pub background: Option<bool>,
    pub environment: Option<&'request InteractionEnvironment>,
    pub response_modalities: Option<&'request [String]>,
    pub response_format: Option<&'request Object>,
    pub response_mime_type: Option<&'request str>,
    pub previous_interaction_id: Option<&'request str>,
    pub extra_headers: BTreeMap<String, String>,
    pub extra_body: Option<&'request Params>,
    pub timeout: Option<Duration>,
    pub request_timeout: RequestTimeout,
    pub custom_llm_provider: Option<&'request str>,
    pub kwargs: &'request IndexMap<String, Json>,
}
pub struct InteractionCreateDeps<'deps, 'resolution> {
    pub clients: &'deps mut HttpClients,
    pub http: &'deps mut Logging,
    pub logging: &'deps mut LoggingState,
    pub redactor: &'deps Redactor,
    pub resolution: &'deps ResolutionContext<'resolution>,
    pub endpoint: &'deps InteractionEndpoint,
    pub ids: &'deps dyn IdSource,
    pub zone: &'deps TimeZone,
    pub limits: ApiLimits,
}
pub struct PollingDeps<'deps, Host, FetchError> {
    pub registry: &'deps mut BackgroundPollRegistry<Host>,
    pub fetch: FetchInteraction<Host, FetchError>,
    pub settings: PollSettings,
}
pub struct AsyncInteractionCreateDeps<'deps, 'resolution, Release, FetchError> {
    pub clients: &'deps mut HttpClients,
    pub http: &'deps mut Logging,
    pub logging: &'deps Arc<Mutex<Option<InteractionLoggingState>>>,
    pub callbacks: &'deps Arc<OwnedSuccessHandler>,
    pub release: Release,
    pub redactor: &'deps Redactor,
    pub resolution: &'deps ResolutionContext<'resolution>,
    pub endpoint: &'deps InteractionEndpoint,
    pub ids: &'deps dyn IdSource,
    pub zone: &'deps TimeZone,
    pub limits: ApiLimits,
    pub polling: PollingDeps<'deps, InteractionLoggingObject<Release>, FetchError>,
}
