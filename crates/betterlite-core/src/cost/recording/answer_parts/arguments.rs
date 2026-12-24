use betterlite_models::tool_signals::response::{OtherView, ToolBillingResponse};
use serde::Deserialize as _;
use serde::de::value::StrDeserializer;

use super::{AnswerParts, AnswerPartsError, answer_kind, field_as, media, tools};
use crate::cost::completion::args::{ChargeInputs, CompletionArgs, ResponseParts, ToolInputs};
use crate::cost::context::CostResponse;
use crate::cost::context::response_time::ResponseTiming;
use crate::cost::image_dispatch::policy::ImageResponseView;
use crate::cost::prepare::{CompletionBillingInput, RerankUnits};
use crate::cost::recording::identity::object_value;
use crate::cost::recording::{CostRequest, view};
use crate::cost::special::replicate::ReplicateStamps;
use crate::cost::special::request::{ImageParts, LoggingView, TranscriptionDuration};
use crate::cost::usage::ResponseKind;
use crate::routes::CallType;

impl<'answer> AnswerParts<'answer> {
    pub fn read(request: &CostRequest<'answer>) -> Result<Self, AnswerPartsError> {
        let call_type = CallType::deserialize(StrDeserializer::new(request.call_type))
            .map_err(|source| AnswerPartsError::CallType { source })?;
        let mut parts = Self {
            call_type,
            cost_response: view::cost_response(request.response),
            image: None,
            transcription: TranscriptionDuration::default(),
            transcript: None,
            rerank: None,
            tools: ToolBillingResponse::Other(OtherView { usage: None }),
            params: tools::parameters(request)?,
        };
        if let Some(fields) = request.body.and_then(object_value) {
            if let Some(CostResponse::Object { response_ms, .. }) = &mut parts.cost_response {
                *response_ms = fields.get("_response_ms");
            }
            match answer_kind(call_type) {
                ResponseKind::Image => parts.image = Some(media::image(fields)?),
                ResponseKind::Transcription => {
                    media::read_transcription(&mut parts, fields, request.response)?;
                }
                ResponseKind::Rerank => {
                    parts.rerank = Some(media::rerank(field_as(fields, "meta")?));
                }
                kind @ (ResponseKind::Chat | ResponseKind::Responses) => {
                    parts.tools = tools::response(kind, fields)?;
                }
                ResponseKind::ChatStream
                | ResponseKind::Embedding
                | ResponseKind::TextCompletion
                | ResponseKind::Speech
                | ResponseKind::SendMessage
                | ResponseKind::DecisionsIr
                | ResponseKind::DecisionsOpenAi
                | ResponseKind::Other => {}
            }
        }
        Ok(parts)
    }

    #[must_use]
    pub fn completion_args<'args>(
        &'args self,
        request: &'args CostRequest<'_>,
    ) -> CompletionArgs<'args> {
        let response = self
            .transcript
            .as_ref()
            .map_or(request.response, |cell| cell.with_referential(|view| view));
        let billing = CompletionBillingInput {
            model: Some(request.model),
            prompt: request.prompt,
            messages: &[],
            completion: "",
            call_type: Some(self.call_type),
            custom_llm_provider: request.custom_llm_provider,
            region_name: request.region_name,
            router_model_id: request.router_model_id,
            custom_pricing: Some(request.custom_pricing),
            base_model: request.base_model,
            optional_params: Some(request.optional_params),
            service_tier: None,
            response: Some(response),
        };
        let tools = ToolInputs {
            response: self.tools.clone(),
            params: self.params.clone(),
            google_maps_requests: None,
        };
        CompletionArgs {
            billing,
            charge: charge(request, self.response_parts(), tools),
        }
    }

    fn response_parts(&self) -> ResponseParts<'_> {
        let response = self
            .image
            .as_ref()
            .map_or(ImageResponseView::Other, ImageResponseView::Image);
        ResponseParts {
            cost_response: self.cost_response.as_ref(),
            image: ImageParts {
                response,
                quality: None,
                image_count: None,
                size: None,
            },
            video_usage: None,
            transcription: self.transcription,
            rerank: self.rerank.as_ref().map(|units| RerankUnits {
                search_units: units.search_units,
                total_tokens: units.total_tokens,
            }),
            protocol: None,
            replicate: ReplicateStamps::default(),
            model_response: None,
        }
    }
}

fn charge<'args>(
    request: &CostRequest<'args>,
    response: ResponseParts<'args>,
    tools: ToolInputs,
) -> ChargeInputs<'args> {
    let timing = request.logging.timing.as_ref().map(|clock| ResponseTiming {
        start_time: clock.start_time,
        end_time: clock.end_time,
        now: clock.now,
    });
    ChargeInputs {
        passthrough_image: false,
        total_time: None,
        data_residency: request.data_residency,
        vertex_location: request.vertex_location,
        custom_cost_per_token: None,
        custom_cost_per_second: None,
        logging: LoggingView {
            model: request.logging.model,
            params: request.logging.params,
            timing,
        },
        response,
        ocr_billing: None,
        vector_response: None,
        search_hidden_params: None,
        server_tool_projection: None,
        tools,
    }
}
