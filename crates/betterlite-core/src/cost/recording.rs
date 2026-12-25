use std::error::Error;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::PriceLookup;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use self::breakdown::CalculatedCost;
use self::view::JsonResponseError;
use crate::cost::completion::usage::logging_usage;
use crate::cost::context::ProviderInference;
use crate::cost::prepare::{ResponseView, TypedResponse};
use crate::cost::realtime::RealtimeBilling;
use crate::cost::special::request::LoggingView;
use crate::cost::usage::ResponseKind;

pub mod answer_parts;
pub mod breakdown;
mod diagnostics;
mod flow;
pub mod hidden;
pub mod identity;
pub mod success;
mod tests;
pub mod view;

pub struct CostRequest<'request> {
    pub model: &'request str,
    pub cache_hit: Option<bool>,
    pub custom_llm_provider: Option<&'request str>,
    pub base_model: Option<&'request str>,
    pub call_type: &'request str,
    pub optional_params: &'request IndexMap<String, Json>,
    pub custom_pricing: bool,
    pub prompt: &'request str,
    pub standard_built_in_tools_params: &'request IndexMap<String, Json>,
    pub router_model_id: Option<&'request str>,
    pub data_residency: Option<&'request str>,
    pub vertex_location: Option<&'request str>,
    pub region_name: Option<&'request str>,
    pub body: Option<&'request Json>,
    pub logging: LoggingView<'request>,
    pub response: &'request ResponseView<'request>,
}

// An adapter lives in another crate, so the port carries its failure without naming its type.
pub type PortFailure = Box<dyn Error + Send + Sync>;

// B068's calculator arrives through the constructor, so this layer never builds its own prices.
#[async_trait::async_trait]
pub trait CostCalculation: Sync {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure>;
}

// B1326's transform lives in betterlite-vertex, which betterlite-core cannot depend on.
pub trait GenerateContentConversion {
    fn convert(&self, body: &Json, model: &str) -> Result<Json, PortFailure>;
}

// B1304's select_region needs the catalog; an adapter outside this crate holds it.
pub trait VertexRegionNormalizer {
    fn region(&self, model: &str, configured: Option<&str>) -> String;
}

// B2207's resolve_region lives in betterlite-bedrock, injected for the same reason.
pub trait MantleRegionResolver {
    fn region(&self, litellm_params: &IndexMap<String, Json>) -> Result<String, PortFailure>;
}

// The shape a caller logs: a typed response, a terminal stream event, a mapping body, a native Gemini body or a realtime session.
pub enum RecordResponse<'request> {
    Body {
        kind: ResponseKind,
        body: &'request Json,
    },
    Typed {
        response: TypedResponse<'request>,
        background: bool,
    },
    Event(&'request Json),
    Json(&'request Json),
    GenerateContent(&'request Json),
    Realtime(&'request RealtimeBilling),
    Absent,
}

pub struct RecordInput<'request> {
    pub response: RecordResponse<'request>,
    pub cache_hit: Option<bool>,
    pub litellm_model_name: Option<&'request str>,
    pub router_model_id: Option<&'request str>,
}

pub struct CostRecorder<'services, Inference> {
    pub calculator: &'services dyn CostCalculation,
    pub lookup: &'services (dyn PriceLookup + Sync),
    pub inference: &'services Inference,
    pub conversion: &'services (dyn GenerateContentConversion + Sync),
    pub regions: &'services (dyn VertexRegionNormalizer + Sync),
    pub mantle: &'services (dyn MantleRegionResolver + Sync),
    pub vertex: &'services VertexSettings,
    pub ptu_cost_attribution: bool,
}

impl<Inference> CostRecorder<'_, Inference>
where
    Inference: ProviderInference + Sync,
{
    // Ports _response_cost_calculator for both the sync header and the async success path.
    pub async fn record(&self, log: &mut LoggingState, input: RecordInput<'_>) -> Option<Decimal> {
        let mut request = flow::ViewRequest {
            cache_hit: input.cache_hit,
            litellm_model_name: input.litellm_model_name,
            router_model_id: input.router_model_id,
            background: false,
            body: None,
        };
        match parse(input.response, &mut request) {
            Parsed::View(parsed) => flow::record_prepared(self, log, parsed, &request).await,
            Parsed::Realtime(record) => match logging_usage(&record.usage) {
                Ok(usage) => {
                    let session = ResponseView::Realtime {
                        record,
                        usage: &usage,
                    };
                    flow::record_prepared(self, log, Ok(Some(session)), &request).await
                }
                Err(error) => {
                    let failed = Err(JsonResponseError::RealtimeUsage(Box::new(error)));
                    flow::record_prepared(self, log, failed, &request).await
                }
            },
            Parsed::GenerateContent(body) => {
                flow::record_generate_content(flow::GenerateContent {
                    recorder: self,
                    log,
                    body,
                    request: &request,
                })
                .await
            }
        }
    }
}

// A native generateContent body is converted before any view is built, and a session owns its projected usage, so both stay apart.
enum Parsed<'request> {
    View(Result<Option<ResponseView<'request>>, JsonResponseError>),
    GenerateContent(&'request Json),
    Realtime(&'request RealtimeBilling),
}

fn parse<'request>(
    response: RecordResponse<'request>,
    request: &mut flow::ViewRequest<'request>,
) -> Parsed<'request> {
    match response {
        RecordResponse::Body { kind, body } => {
            request.background = view::background(body);
            request.body = Some(body);
            Parsed::View(view::typed_body(kind, body).map(Some))
        }
        RecordResponse::Typed {
            response: typed,
            background,
        } => {
            request.background = background;
            Parsed::View(Ok(Some(ResponseView::Typed(typed))))
        }
        RecordResponse::Event(event) => Parsed::View(view::event_view(event)),
        RecordResponse::Json(body) => {
            request.background = view::background(body);
            Parsed::View(view::body_view(body))
        }
        RecordResponse::GenerateContent(body) => {
            request.background = view::background(body);
            Parsed::GenerateContent(body)
        }
        RecordResponse::Realtime(record) => Parsed::Realtime(record),
        RecordResponse::Absent => Parsed::View(Ok(None)),
    }
}
