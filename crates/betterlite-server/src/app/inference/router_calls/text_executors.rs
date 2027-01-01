mod stream;
pub(super) mod tests;

use std::sync::{Arc, Weak};
use std::time::Duration;

use crate::routes::chat::provider_fields::provider_body;
use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_bedrock::marengo_embeddings::params as marengo;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_core::operation::text_stream::TextStreamResult;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::message::set_class_message;
use betterlite_error::{parse::extract_facts, status::status_error_class};
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::projections::parameter_names::EMBEDDING_PARAMETER_NAMES;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::codestral_records::options::SUPPORTED_PARAMS as FIM_PARAMS;
use betterlite_openai::infinity_embedding::SUPPORTED_OPENAI_PARAMS as INFINITY_PARAMS;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_execution::request::accepts;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_openai::text_completion_request::{
    CUSTOM_PROMPT_PARAMS, extra_body::EXTRA_BODY_PARAMS,
};
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::RouterCompletion;
use opentelemetry::Context;
use serde_json::Number;

use self::stream::TextChunks;
use super::{CallExecutors, RouterSeam, chat_target};
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::router_routing::single::Intake;
use crate::state::ServerState;

pub(crate) const COMPLETION: &str = "atext_completion";
pub(crate) const EMBEDDING: &str = "aembedding";
pub(crate) const INVALID_ROW: &str = "the embedding deployment could not be decoded";

struct TextExecutor {
    state: Weak<ServerState>,
    target: ChatTarget,
    metadata: Arc<dyn ResponseMetadataUpdater>,
    clock: Arc<dyn WrapperClock>,
}

pub(super) fn text_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    completion: &RouterCompletion,
) -> CallExecutors {
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(TextExecutor {
        state: Arc::downgrade(state),
        target: chat_target(state, seam),
        clock: Arc::clone(&completion.parts.clock),
        metadata: Arc::clone(&completion.parts.metadata),
    });
    vec![
        (COMPLETION.to_owned(), Arc::clone(&executor)),
        (EMBEDDING.to_owned(), executor),
    ]
}

pub(crate) struct ProviderCall<'call> {
    pub(crate) server: Arc<ServerState>,
    pub(crate) request: &'call GenericRequest,
    pub(crate) row: ChatDeployment,
    pub(crate) fields: JsonMap,
    pub(crate) data: JsonMap,
    pub(crate) intake: Option<&'call Intake>,
}

pub(crate) enum Output {
    Message(Json),
    Stream(TextStreamResult),
}

pub(crate) type Answer = (Output, HiddenParams);

pub(crate) fn failed(status: u16, message: &str) -> GenericError {
    let facts = extract_facts(&[], Some(status));
    let mut class = status_error_class(&facts, message, "openai", None, None)
        .unwrap_or_else(|| plain_error(message));
    set_class_message(&mut class, message.to_owned());
    GenericError::from(class)
}

impl ProviderCall<'_> {
    pub(crate) fn hidden(&self, headers: &HeaderMap, time: Duration) -> HiddenParams {
        let row = &self.row;
        let provider = ResponseHeaders::from(headers);
        let additional = process_response_headers(HeaderSource::Upstream(&provider.0));
        let millis = Number::from_f64(time.as_secs_f64().mul_add(1000.0, 0.0));
        let group = Json::Text(row.model_group.clone());
        let duration = millis.map_or(Json::Null, Json::Number);
        HiddenParams::from([
            ("model_id".to_owned(), Json::Text(row.model_id.clone())),
            ("api_base".to_owned(), Json::Text(row.api_base.clone())),
            ("model_group".to_owned(), group),
            ("additional_headers".to_owned(), Json::Object(additional)),
            ("_response_ms".to_owned(), duration),
        ])
    }

    pub(crate) fn attempt_dispatch(&self) -> Arc<Dispatch> {
        let log = Arc::new(TracingCallLog);
        let rows = vec![self.row.clone()];
        Arc::new(Dispatch::new(rows, Arc::new(NoRules), log))
    }

    pub(crate) fn provider_error(&self, status: u16, message: &str) -> GenericError {
        let error = RawException {
            model: self.row.litellm_model.clone(),
            custom_llm_provider: Provider::slug(&self.row).to_owned(),
            error_str: message.to_owned(),
            status_code: Some(status),
            status_code_is_synthesized: false,
            message: None,
            body: None,
            exception_type: String::new(),
        };
        let class = dispatch(&DispatchInput::Raw(Box::new(error)), &self.server.redactor);
        GenericError::from(class)
    }
}

fn provider_option(name: &str) -> bool {
    const EMBEDDING_OPTIONS: &str = "task_type truncate output_dimensionality title auto_truncate \
        embeddingDimension embeddingPurpose embedding_dimension embeddingTypes embedding_types normalize wait_for_model use_cache top_k \
        min_length max_length output_dimension max_time repetition_penalty model_id output_s3_uri";
    name == "prompt"
        || EMBEDDING_PARAMETER_NAMES.contains(&name)
        || INFINITY_PARAMS.contains(&name)
        || marengo::MARENGO_SHARED_PARAMS.contains(&name)
        || marengo::MARENGO_2_7_ONLY_PARAMS.contains(&name)
        || accepts(name)
        || SUPPORTED_PARAMS.contains(&name)
        || FIM_PARAMS.contains(&name)
        || CUSTOM_PROMPT_PARAMS.contains(&name)
        || EXTRA_BODY_PARAMS.contains(&name)
        || EMBEDDING_OPTIONS.split_whitespace().any(|key| key == name)
}

fn parameters(
    request: &GenericRequest,
    intake: Option<&Intake>,
) -> Result<(JsonMap, JsonMap), GenericError> {
    let mut data = intake.map(|sent| sent.data.clone()).unwrap_or_default();
    // Only the unchanged bound prompt needs its original token or string array restored.
    let array = data.get("prompt").filter(|value| value.is_array());
    let bound = array.map(|value| Json::Text(value.to_string()));
    for (name, value) in &request.args {
        if (provider_option(name) || data.contains_key(name))
            && !(name == "prompt" && bound.as_ref() == Some(value))
        {
            data.insert(name.clone(), converted(value)?);
        }
    }
    let options = "base_model provider_specific_header provider_affinity_header session_id litellm_session_id";
    let accepted = CUSTOM_PROMPT_PARAMS
        .into_iter()
        .chain(options.split_whitespace());

    let controls = "api_key api_base model_info litellm_metadata num_retries router_settings_override _router_weights \
        fallbacks context_window_fallbacks content_policy_fallbacks";
    for name in controls.split_whitespace() {
        data.remove(name);
    }
    // Keep the provider name until the route applies the client's naming policy.
    let fields = provider_body(&JsonMap::new(), &data, accepted);
    Ok((fields, data))
}

impl TextExecutor {
    async fn dispatch(&self, request: &GenericRequest) -> Result<Answer, GenericError> {
        let server = self
            .state
            .upgrade()
            .ok_or_else(|| plain_error("the server has stopped"))?;
        let row = self.target.pick(&request.args).map_err(|error| {
            if request.call_type == EMBEDDING && request.args.contains_key("model_info") {
                failed(500, INVALID_ROW)
            } else {
                GenericError::from(error.class)
            }
        })?;
        let context = Context::current();
        // An embedding for a nested cache lookup has its own inputs.
        let intake = context.get::<Intake>().filter(|sent| {
            request
                .logging
                .as_ref()
                .is_some_and(|handle| Arc::ptr_eq(&handle.state, &sent.logging))
        });
        let (fields, data) = parameters(request, intake)?;
        let mut call = ProviderCall {
            server,
            request,
            row,
            fields,
            data,
            intake,
        };
        match request.call_type.as_str() {
            COMPLETION => Box::pin(call.complete()).await,
            EMBEDDING => Box::pin(call.embed()).await,
            name => Err(GenericError::UnknownCallType(name.to_owned())),
        }
    }

    async fn answered(
        &self,
        request: &GenericRequest,
        times: CallTimes,
        (output, mut hidden): Answer,
    ) -> Result<GenericOutcome, GenericError> {
        let model = text_of(&request.args, "model");
        let (body, stream) = match output {
            Output::Message(value) => (Some(value), None),
            Output::Stream(value) => (None, Some(value)),
        };
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: model.as_deref(),
            request: &request.args,
            times,
            answer: body.as_ref(),
        };
        self.metadata.update(Some(&mut hidden), update).await;
        if let Some(stream) = stream {
            let group = hidden.get("model_group").cloned();
            if let (Some(model_group), Some(Json::Object(headers))) =
                (group, hidden.get_mut("additional_headers"))
            {
                headers.insert("x-litellm-model-group".to_owned(), model_group);
            }
            return Ok(GenericOutcome::Stream(Box::new(TextChunks {
                body: stream.body,
                hidden,
                model,
            })));
        }
        let Some(Json::Object(mut object)) = body else {
            return Err(failed(500, "the provider response must be an object"));
        };
        object.insert("_hidden_params".to_owned(), Json::Object(hidden));
        Ok(GenericOutcome::Json(Json::Object(object)))
    }
}

#[async_trait]
impl GenericCallExecutor for TextExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        let answer = Box::pin(self.dispatch(&request)).await?;
        let times = CallTimes {
            start,
            end: self.clock.now(),
        };
        self.answered(&request, times, answer).await
    }
}
