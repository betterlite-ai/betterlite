use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::interactions::create::request::{
    AsyncInteractionCreateDeps, InteractionCreateRequest, InteractionEndpoint,
    InteractionEnvironment, PollingDeps,
};
use betterlite_core::api::interactions::create::{AsyncFailure, CreateAnswer, acreate};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::AsyncResponsesAnswer;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_http::interactions::base::{Logging, Params};
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_interactions::types::tools::Tool;
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use jiff::tz::TimeZone;
use secrecy::SecretString;
use serde::Deserialize;

use super::Routes;
use super::calls::{Configs, Failure, decode};
use super::polls::Registry;
use super::reply::Answer;
use crate::stream_chunks::restamp::should_return_raw_model_name;

#[derive(Deserialize)]
struct Creation {
    model: Option<String>,
    agent: Option<String>,
    input: Option<InteractionInput>,
    tools: Option<Vec<Tool>>,
    system_instruction: Option<String>,
    generation_config: Option<InteractionObject>,
    stream: Option<bool>,
    store: Option<bool>,
    background: Option<bool>,
    environment: Option<InteractionEnvironment>,
    response_modalities: Option<Vec<String>>,
    response_format: Option<InteractionObject>,
    response_mime_type: Option<String>,
    previous_interaction_id: Option<String>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<Params>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

impl Creation {
    fn request(
        &mut self,
        request_timeout: RequestTimeout,
    ) -> Result<InteractionCreateRequest<'_>, Failure> {
        let timeout = self.timeout.map(Duration::try_from_secs_f64).transpose()?;
        Ok(InteractionCreateRequest {
            model: self.model.as_deref(),
            agent: self.agent.as_deref(),
            input: self.input.as_ref(),
            tools: self.tools.as_deref(),
            system_instruction: self.system_instruction.as_deref(),
            generation_config: self.generation_config.as_ref(),
            stream: self.stream,
            store: self.store,
            background: self.background,
            environment: self.environment.as_ref(),
            response_modalities: self.response_modalities.as_deref(),
            response_format: self.response_format.as_ref(),
            response_mime_type: self.response_mime_type.as_deref(),
            previous_interaction_id: self.previous_interaction_id.as_deref(),
            extra_headers: self.extra_headers.take().unwrap_or_default(),
            extra_body: self.extra_body.as_ref(),
            timeout,
            request_timeout,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            kwargs: &self.kwargs,
        })
    }
}

pub(super) async fn create<Release>(
    routes: &Routes<Release>,
    data: Object,
    handles: StreamHandles,
    configs: &Configs,
    client_model: Option<&str>,
) -> Result<Answer, Failure>
where
    Release: ReservationRelease + Clone + 'static,
{
    let mut fields: Creation = decode(data)?;
    let endpoint = InteractionEndpoint {
        api_base: fields.api_base.take(),
        api_key: fields.api_key.take(),
    };
    let request = fields.request(routes.server.config.sections.routing_timeouts.global)?;
    let mut registry = Registry::default();
    let deps = AsyncInteractionCreateDeps {
        clients: &mut routes.clients(),
        http: &mut Logging::default(),
        logging: &handles.state,
        callbacks: &handles.callbacks,
        release: routes.release.clone(),
        redactor: &routes.server.executor.redactor,
        resolution: &routes.google.tables.context(),
        endpoint: &endpoint,
        now: &SystemTime::now,
        ids: &UuidV4,
        zone: &TimeZone::UTC,
        limits: ApiLimits::default(),
        polling: PollingDeps {
            registry: &mut registry,
            fetch: routes.fetch(configs),
            settings: routes.polling,
        },
    };
    match Box::pin(acreate(deps, configs, &NativeOnly, (), &request)).await? {
        CreateAnswer::Complete(mut response) => {
            let visible = client_model.filter(|_| !should_return_raw_model_name(request.kwargs));
            if let Some(name) = visible {
                response.model = Some(name.to_owned());
            }
            if let Some(id) = &response.id {
                routes.track(id, registry);
            }
            Answer::json(response.as_ref(), &response.hidden_params)
        }
        CreateAnswer::Native(stream) => Answer::stream(stream),
        CreateAnswer::Bridge(_) => Err(Failure::Bridge),
    }
}

// B098 connects the Responses operation inside the SDK. No Google interaction uses this port.
#[derive(Debug, thiserror::Error)]
#[error("this provider requires the Responses bridge")]
pub(super) struct NativeOnly;

pub(super) type CreateFailure = AsyncFailure<Configs, NativeOnly>;

#[async_trait]
impl AsyncResponsesOperation for NativeOnly {
    type Context = ();
    type Error = Self;

    async fn aresponses(
        &self,
        _request: &ResponsesRequest,
        (): (),
    ) -> Result<AsyncResponsesAnswer<Self>, Self> {
        Err(Self)
    }
}

impl OperationFailure for NativeOnly {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        ErrorClass::BadRequest(Box::new(ResponseDetails::for_provider(
            self.to_string(),
            Some(scope.model.to_owned()),
            scope.provider,
        )))
    }
}
