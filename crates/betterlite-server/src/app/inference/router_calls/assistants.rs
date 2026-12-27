use crate::api::assistant_dispatch::AssistantDispatcher;
use crate::api::assistant_dispatch::client::{AssistantClient, SuppliedClass};
use crate::api::assistant_dispatch::error::{AssistantDispatchError as Dispatch, AssistantFailure};
use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::assistant_dispatch::outcome::AssistantOutcome;
use crate::api::assistant_dispatch::request::AssistantRequest;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::router_routing::failure::stream_failure;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::assistant_run_sdk::error::{
    AssistantRunError as Run, failed, map_failure,
};
use betterlite_core::api::assistant_run_sdk::service::RunOutcome;
use betterlite_error::envelope::WireField;
use betterlite_error::error::details::{
    ApiDetails, RateLimitDetails, ResponseDetails as Details, TimeoutDetails, TimeoutStatus,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::thread_runs::error::ThreadRunsError;
use betterlite_openai::thread_runs::stream::{RunEventStream, RunStream};
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Assistants};
use futures_util::StreamExt as _;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

pub(super) struct AssistantAdapter(pub(super) Weak<ServerState>);

#[derive(Deserialize)]
struct Arguments {
    operation: AssistantOperation,
    client: Option<Supplied>,
    #[serde(flatten)]
    data: BTreeMap<String, Json>,
}
#[derive(Deserialize)]
struct Supplied {
    class: SuppliedClass,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    api_version: Option<String>,
    timeout: Option<f64>,
    max_retries: Option<i64>,
    organization: Option<String>,
}
impl From<Supplied> for AssistantClient {
    fn from(client: Supplied) -> Self {
        Self {
            class: client.class,
            api_key: client.api_key,
            api_base: client.api_base,
            api_version: client.api_version,
            timeout: client.timeout,
            max_retries: client.max_retries,
            organization: client.organization,
        }
    }
}
#[async_trait]
impl Assistants for AssistantAdapter {
    async fn assistants(&self, request: GenericRequest) -> Answer {
        let server = self
            .0
            .upgrade()
            .ok_or_else(|| GenericError::from(plain_error("router closed")))?;
        let mut args: Arguments = serde_json::to_vec(&request.args)
            .and_then(|wire| serde_json::from_slice(&wire))
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let path = args
            .operation
            .installed()
            .1
            .and_then(|key| args.data.remove(key));
        let id = match &path {
            Some(Json::Text(value)) => Some(value.as_str()),
            Some(Json::Null) | None => None,
            Some(Json::List(_) | Json::Object(_) | Json::Number(_) | Json::Bool(_)) => {
                return Err(GenericError::from(plain_error(
                    "assistant or thread id must be text",
                )));
            }
        };
        let call = AssistantRequest {
            operation: args.operation,
            data: &args.data,
            thread_id: id,
            assistant_id: id,
            client: args.client.map(AssistantClient::from),
            event_handler: None,
        };
        dispatch(&server, &call).await
    }
}

async fn dispatch(server: &ServerState, request: &AssistantRequest<'_>) -> Answer {
    let known_model_names = BTreeSet::new();
    let custom_providers = BTreeSet::new();
    let snapshot = server.shared.model_cost.load();
    let resolution = ResolutionContext {
        catalog: snapshot.catalog.as_ref(),
        known_model_names: &known_model_names,
        custom_providers: &custom_providers,
        environment: &server.shared.environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(&server.config),
    };
    let sections = &server.config.sections;
    let dispatcher = AssistantDispatcher {
        settings: &sections.assistant_settings,
        resources: &sections.resource_sdk_settings,
        secrets: &server.shared.live_secrets,
        azure: &sections.azure_endpoints,
        environment: &server.shared.environment,
        sources: NoSources,
        resolution: &resolution,
        redactor: &server.executor.redactor,
        transport: Arc::new(server.shared.client.clone()),
        limits: ApiLimits::default(),
    };
    let answer = dispatcher
        .dispatch(request)
        .await
        .map_err(|error| GenericError::from(dispatch_error(error, &server.executor.redactor)))?;
    outcome(answer).await
}

async fn outcome(answer: AssistantOutcome<RunStream<ProxiedClient>>) -> Answer {
    let body = match answer {
        AssistantOutcome::Assistant(value) => serde_json::to_vec(&value),
        AssistantOutcome::Assistants(value) => serde_json::to_vec(&value),
        AssistantOutcome::Deleted(value) => serde_json::to_vec(&value),
        AssistantOutcome::Thread(value) => serde_json::to_vec(&value),
        AssistantOutcome::Message(value) => serde_json::to_vec(&value),
        AssistantOutcome::Messages(value) => serde_json::to_vec(&value),
        AssistantOutcome::Run(RunOutcome::Polled(value)) => serde_json::to_vec(&value),
        AssistantOutcome::Run(RunOutcome::Streaming(stream)) => {
            let events = stream
                .events()
                .await
                .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
            return Ok(stream_outcome(events));
        }
    }
    .and_then(|bytes| serde_json::from_slice(&bytes))
    .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    Ok(GenericOutcome::Json(body))
}

pub(super) fn stream_outcome(events: RunEventStream) -> GenericOutcome {
    let items = events
        .map(|event| {
            event
                .and_then(|value| serde_json::to_string(&value).map_err(ThreadRunsError::Malformed))
                .map(StreamItem::Text)
                .map_err(|error| stream_failure(error.to_string()))
        })
        .boxed();
    GenericOutcome::Stream(Box::new(SourceStream {
        items,
        hidden: HiddenParams::new(),
    }))
}

pub(super) fn dispatch_error(error: Dispatch, redactor: &Redactor) -> ErrorClass {
    match error {
        Dispatch::Failure { failure } => provider_error(*failure),
        Dispatch::Message(failure) => failure.class,
        Dispatch::Thread { failure } => failure.class,
        Dispatch::Run(run) => match run.as_ref() {
            Run::Mapped(failure) => failure.class.clone(),
            Run::Dispatch(source) => map_failure("openai", source, redactor).class,
            Run::Unsupported { .. } => {
                failed("openai", run.to_string(), Some(400), None, redactor).class
            }
            Run::DuplicateStream
            | Run::Timeout(_)
            | Run::InvalidTimeout { .. }
            | Run::InvalidTimeoutText { .. }
            | Run::InvalidExtraBody
            | Run::Secret(_) => plain_error(&run.to_string()),
        },
        Dispatch::Exception { .. }
        | Dispatch::KeyError { .. }
        | Dispatch::TypeError { .. }
        | Dispatch::Invalid { .. }
        | Dispatch::Definitions(_)
        | Dispatch::ReadDelete(_) => plain_error(&error.to_string()),
    }
}

fn provider_error(failure: AssistantFailure) -> ErrorClass {
    let Some(status) = failure.status else {
        return plain_error(&failure.message);
    };
    let text = |field| match field {
        WireField::Text(value) => Some(value),
        WireField::Null | WireField::Missing(_) => None,
    };
    let context = ErrorContext {
        message: failure.message,
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: text(failure.kind),
        body_param: text(failure.param),
        body_code: text(failure.code),
    };
    family(&failure.class, status, context)
}

// B2489 already ran exception_type, so its class name picks the family and the status stays as it mapped it
fn family(class: &str, status: u16, context: ErrorContext) -> ErrorClass {
    let code = Some(status);
    match class {
        "AuthenticationError" => {
            ErrorClass::Authentication(Box::new(Details::with_status(context, code)))
        }
        "NotFoundError" => ErrorClass::NotFound(Box::new(Details::with_status(context, code))),
        "PermissionDeniedError" => {
            ErrorClass::PermissionDenied(Box::new(Details::with_status(context, code)))
        }
        "BadRequestError" => ErrorClass::BadRequest(Box::new(Details::with_status(context, code))),
        "UnprocessableEntityError" => {
            ErrorClass::UnprocessableEntity(Box::new(Details::with_status(context, code)))
        }
        "ContextWindowExceededError" => {
            ErrorClass::ContextWindowExceeded(Box::new(Details::with_status(context, code)))
        }
        "ContentPolicyViolationError" => {
            ErrorClass::ContentPolicyViolation(Box::new(Details::with_status(context, code)))
        }
        "ServiceUnavailableError" => ErrorClass::ServiceUnavailable(Box::new(context)),
        "BadGatewayError" => ErrorClass::BadGateway(Box::new(context)),
        "InternalServerError" => ErrorClass::InternalServer(Box::new(context)),
        "APIConnectionError" => ErrorClass::ApiConnection(Box::new(context)),
        "APIResponseValidationError" => ErrorClass::ApiResponseValidation(Box::new(context)),
        "UnsupportedParamsError" => ErrorClass::UnsupportedParams(Box::new(context)),
        "Timeout" => ErrorClass::Timeout(Box::new(TimeoutDetails {
            context,
            original_status: TimeoutStatus(status),
        })),
        "RateLimitError" => ErrorClass::RateLimit(Box::new(RateLimitDetails {
            context,
            category: RateLimitCategory::VendorRateLimit,
            dimension: None,
            headers: BTreeMap::new(),
        })),
        _ => ErrorClass::Api(Box::new(ApiDetails { status, context })),
    }
}
