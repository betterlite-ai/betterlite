use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_azure::credentials::source::CredentialSources;
use betterlite_config::sections::assistant_settings::Settings;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::assistant_read_delete::error::AssistantReadDeleteError;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::{AssistantSdkError, NoSources};
use betterlite_core::api::assistant_records::error::{Entry, Raised, raised};
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::assistants::records::{AssistantDeleted, AssistantObject, AssistantPage};
use betterlite_openai::assistants::transport::AssistantsTransport;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::stream::{RunStream, RunStreamTransport};
use betterlite_redact::secret::Redactor;
use serde::Serialize;

use super::failure::{HandledFailure, RouteFailure};
use crate::api::assistant_dispatch::AssistantDispatcher;
use crate::api::assistant_dispatch::error::{AssistantDispatchError, AssistantFailure};
use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::assistant_dispatch::outcome::AssistantOutcome;
use crate::api::assistant_dispatch::request::AssistantRequest;
use crate::state::ServerState;

// The three legacy handlers, in the order the decorators above them name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectOperation {
    List,
    Create,
    Delete,
}

impl ObjectOperation {
    // the installed Router wrapper each handler awaits
    pub(super) const fn dispatcher(self) -> AssistantOperation {
        match self {
            Self::List => AssistantOperation::ListAssistants,
            Self::Create => AssistantOperation::CreateAssistant,
            Self::Delete => AssistantOperation::DeleteAssistant,
        }
    }

    // the function name the failure log line prints
    pub(super) const fn function(self) -> &'static str {
        match self {
            Self::List => "get_assistants",
            Self::Create => "create_assistant",
            Self::Delete => "delete_assistant",
        }
    }
}

// The SDK object the route serializes; the assistant is boxed because it carries every optional field.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ObjectRecord {
    Object(Box<AssistantObject>),
    Page(AssistantPage),
    Deleted(AssistantDeleted),
}

// The response object and the hidden parameters the success tail reads off it.
pub(crate) struct ObjectReply {
    pub(crate) record: ObjectRecord,
    pub(crate) hidden: JsonMap,
}

#[async_trait]
pub(crate) trait AssistantObjects: Send + Sync {
    async fn call(
        &self,
        operation: ObjectOperation,
        data: &RequestData,
        assistant_id: Option<&str>,
    ) -> Result<ObjectReply, HandledFailure>;
}

// The production callee: B2489's dispatcher over the server's own transport and credential state.
pub(crate) struct DispatcherObjects<T, S = NoSources> {
    pub(crate) server: Arc<ServerState>,
    pub(crate) transport: Arc<T>,
    pub(crate) sources: S,
    pub(crate) limits: ApiLimits,
}

#[async_trait]
impl<T, S> AssistantObjects for DispatcherObjects<T, S>
where
    T: AssistantsTransport + RunStreamTransport,
    S: CredentialSources + Clone + Send + Sync,
{
    async fn call(
        &self,
        operation: ObjectOperation,
        data: &RequestData,
        assistant_id: Option<&str>,
    ) -> Result<ObjectReply, HandledFailure> {
        let fields = request_fields(data);
        let config = &self.server.config;
        let environment = &self.server.shared.environment;
        let names: BTreeSet<String> = BTreeSet::new();
        let snapshot = self.server.shared.model_cost.load();
        // the dispatcher resolves the provider exactly as the chat dispatcher does
        let resolution = ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: &names,
            custom_providers: &names,
            environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::from(config),
        };
        let dispatcher = AssistantDispatcher {
            settings: &config.sections.assistant_settings,
            resources: &config.sections.resource_sdk_settings,
            secrets: &self.server.shared.live_secrets,
            azure: &config.sections.azure_endpoints,
            environment,
            sources: self.sources.clone(),
            resolution: &resolution,
            redactor: &self.server.executor.redactor,
            transport: Arc::clone(&self.transport),
            limits: self.limits,
        };
        let request = assistant_request(operation, &fields, assistant_id);
        let failure_context = FailureContext {
            fields: &fields,
            settings: &config.sections.assistant_settings,
            redactor: &self.server.executor.redactor,
        };
        match dispatcher.dispatch(&request).await {
            Ok(outcome) => reply(outcome),
            Err(error) => Err(dispatch_failure(error, &failure_context)),
        }
    }
}

// The request data as the dispatcher's own map, which loses the caller's key order.
fn request_fields(data: &RequestData) -> BTreeMap<String, Json> {
    data.iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

// The kwargs the installed wrapper receives: the route's data plus the path id delete passes.
const fn assistant_request<'request>(
    operation: ObjectOperation,
    data: &'request BTreeMap<String, Json>,
    assistant_id: Option<&'request str>,
) -> AssistantRequest<'request> {
    AssistantRequest {
        operation: operation.dispatcher(),
        data,
        thread_id: None,
        assistant_id,
        client: None,
        event_handler: None,
    }
}

fn reply<T>(outcome: AssistantOutcome<RunStream<T>>) -> Result<ObjectReply, HandledFailure> {
    let (record, hidden) = match outcome {
        AssistantOutcome::Assistant(object) => (ObjectRecord::Object(object), JsonMap::new()),
        AssistantOutcome::Assistants(page) => (ObjectRecord::Page(page), JsonMap::new()),
        AssistantOutcome::Deleted(deleted) => (ObjectRecord::Deleted(deleted), JsonMap::new()),
        // the three object operations never reach the thread, message or run wrappers
        AssistantOutcome::Thread(_)
        | AssistantOutcome::Message(_)
        | AssistantOutcome::Messages(_)
        | AssistantOutcome::Run(_) => {
            return Err(HandledFailure::Raised(RouteFailure::plain(String::from(
                "the assistant dispatcher answered the wrong operation",
            ))));
        }
    };
    Ok(ObjectReply { record, hidden })
}

// What every failure conversion reads off the request and the server config.
struct FailureContext<'context> {
    fields: &'context BTreeMap<String, Json>,
    settings: &'context Settings,
    redactor: &'context Redactor,
}

fn dispatch_failure(error: AssistantDispatchError, context: &FailureContext<'_>) -> HandledFailure {
    let raised_failure = match error {
        AssistantDispatchError::Failure { failure } => route_failure(&failure),
        AssistantDispatchError::ReadDelete(read_delete) => {
            read_delete_failure(*read_delete, context)
        }
        AssistantDispatchError::Definitions(definitions) => {
            sdk_failure(&Raised::from(definitions), context)
        }
        AssistantDispatchError::Exception { message }
        | AssistantDispatchError::TypeError { message }
        | AssistantDispatchError::Invalid { message } => RouteFailure::plain(message),
        AssistantDispatchError::KeyError { key } => RouteFailure::plain(format!("'{key}'")),
        AssistantDispatchError::Thread { failure: thread } => {
            RouteFailure::plain(thread.error.to_string())
        }
        AssistantDispatchError::Message(message) => RouteFailure::plain(message.error.to_string()),
        AssistantDispatchError::Run(run_error) => RouteFailure::plain(run_error.to_string()),
    };
    HandledFailure::Raised(raised_failure)
}

fn read_delete_failure(
    error: AssistantReadDeleteError<AssistantSdkError>,
    context: &FailureContext<'_>,
) -> RouteFailure {
    match error {
        AssistantReadDeleteError::Limits(limit) => limit_failure(limit),
        AssistantReadDeleteError::Timeout(timeout) => RouteFailure::plain(timeout.to_string()),
        AssistantReadDeleteError::Secret(secret) => RouteFailure::plain(secret.to_string()),
        AssistantReadDeleteError::MissingAssistantId => RouteFailure::plain(String::from(
            "assistant_id is required for delete_assistant",
        )),
        AssistantReadDeleteError::Dispatch(AssistantSdkError::Assistants(assistants)) => {
            sdk_failure(&Raised::Assistants(assistants), context)
        }
        AssistantReadDeleteError::Dispatch(AssistantSdkError::Definitions(definitions)) => {
            sdk_failure(&Raised::from(definitions), context)
        }
        // the four field-bearing variants become a Failure before the route sees them
        AssistantReadDeleteError::Unsupported { .. }
        | AssistantReadDeleteError::InvalidFlag { .. }
        | AssistantReadDeleteError::MissingReply { .. }
        | AssistantReadDeleteError::MismatchedReply => RouteFailure::plain(String::from(
            "the assistant SDK answered an invalid read or delete",
        )),
    }
}

fn limit_failure(error: ApiLimitError) -> RouteFailure {
    let fields = error.fields();
    RouteFailure {
        status: Some(fields.status),
        kind: WireField::Text(fields.error_type.to_owned()),
        param: WireField::Text(fields.param.to_owned()),
        code: WireField::Text(fields.code.to_owned()),
        message: error.to_string(),
    }
}

// The facade's exception_type call: model is empty for the two read/delete wrappers.
fn sdk_failure(raised_error: &Raised, context: &FailureContext<'_>) -> RouteFailure {
    let provider = provider_name(context);
    let create_failure = raised(raised_error, "", &provider, Entry::Async, context.redactor);
    route_failure(&AssistantFailure::from(create_failure))
}

fn provider_name(context: &FailureContext<'_>) -> String {
    match context.fields.get("custom_llm_provider") {
        Some(Json::Text(provider)) => provider.clone(),
        Some(Json::Null) | None => context
            .settings
            .config
            .as_ref()
            .and_then(|config| config.custom_llm_provider.clone())
            .unwrap_or_default(),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => String::new(),
    }
}

// the dispatcher's own failure carries the attributes the legacy handler reads off the exception
fn route_failure(failure: &AssistantFailure) -> RouteFailure {
    RouteFailure {
        status: failure.status,
        kind: failure.kind.clone(),
        param: failure.param.clone(),
        code: failure.code.clone(),
        message: failure.message.clone(),
    }
}
