use betterlite_core::cost::context::response_time::ResponseTiming as CostTiming;
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::cost::recording::answer_parts::{answer_kind, answer_view};
use betterlite_core::cost::recording::identity::metadata::{base_model, uses_custom_pricing};
use betterlite_core::cost::recording::{CostRequest, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_logging::fields::timestamps::Moment;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::metadata::MetadataUpdate;
use indexmap::IndexMap;
use serde::Deserialize as _;
use serde::de::value::{Error as ParseError, StrDeserializer};

use super::text;

const SPEECH_CALL_TYPES: [&str; 2] = ["speech", "aspeech"];

// The CostRequest values owned here, so the request can borrow them
pub(super) struct Priced<'answer> {
    view: ResponseView<'answer>,
    base_model: Option<String>,
    custom_pricing: bool,
    start: Moment,
    end: Moment,
    tools: IndexMap<String, Json>,
}

impl<'answer> Priced<'answer> {
    pub(super) fn read(
        answer: &'answer Json,
        hidden: &'answer JsonObject,
        update: &MetadataUpdate<'_>,
    ) -> Result<Self, PortFailure> {
        let call_type =
            CallType::deserialize(StrDeserializer::<ParseError>::new(update.call_type))?;
        let mut view = answer_view(answer_kind(call_type), answer)?;
        // the answer's _hidden_params were lifted out for the stamp, and completion_cost still reads them
        if let ResponseView::Typed(typed) = &mut view {
            typed.hidden_params = Some(hidden);
        }
        Ok(Self {
            view,
            base_model: base_model(update.request)?,
            custom_pricing: uses_custom_pricing(update.request)?,
            start: Moment::DateTime(update.times.start),
            end: Moment::DateTime(update.times.end),
            tools: IndexMap::new(),
        })
    }

    // the logging object's fields, read from the request the deployment saw
    pub(super) fn request<'cost>(
        &'cost self,
        answer: &'cost Json,
        update: &'cost MetadataUpdate<'cost>,
        router_model_id: Option<&'cost str>,
    ) -> CostRequest<'cost> {
        let request = update.request;
        // _prompt_for_cost_calculation: speech is priced by its input text
        let prompt = if SPEECH_CALL_TYPES.contains(&update.call_type) {
            text(request.get("input")).unwrap_or_default()
        } else {
            ""
        };
        CostRequest {
            model: update.model.unwrap_or_default(),
            cache_hit: Some(false),
            custom_llm_provider: text(request.get("custom_llm_provider")),
            base_model: self.base_model.as_deref(),
            call_type: update.call_type,
            optional_params: request,
            custom_pricing: self.custom_pricing,
            prompt,
            standard_built_in_tools_params: &self.tools,
            router_model_id,
            data_residency: text(request.get("data_residency")),
            vertex_location: None,
            region_name: None,
            body: Some(answer),
            logging: LoggingView {
                model: update.model,
                params: Some(request),
                timing: Some(CostTiming {
                    start_time: Some(&self.start),
                    end_time: Some(&self.end),
                    now: &self.end,
                }),
            },
            response: &self.view,
        }
    }
}

// the request's model_info.id, which LiteLLM passes as router_model_id
pub(super) fn model_info_id(request: &JsonObject) -> Option<&str> {
    let Some(Json::Object(model_info)) = request.get("model_info") else {
        return None;
    };
    text(model_info.get("id"))
}
