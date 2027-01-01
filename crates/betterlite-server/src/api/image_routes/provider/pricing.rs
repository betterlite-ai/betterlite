use std::mem;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::{CostRequest, answer_parts::AnswerParts};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_models::image_cost::ImageUsageView;
use betterlite_models::image_cost::pricing::{flat_image_cost, resolve_image_model_info};
use betterlite_models::image_cost::usage::{ImageUsageCostRequest, image_usage_cost};
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::{RESPONSE_COST_HEADER, cost_value};
use chrono::Utc;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::super::transport::Recorded;
use super::{EDIT, ImageProvider};
use crate::cost_service::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::state::ServerState;

impl Recorded {
    fn edit_headers(&mut self, deployment: &ChatDeployment) {
        for (name, value) in [
            ("x-litellm-model-name", &deployment.litellm_model),
            ("x-litellm-model-group", &deployment.model_group),
        ] {
            self.additional
                .insert(name.to_owned(), Json::Text(value.clone()));
        }
    }

    pub(crate) async fn image_metadata(
        mut self,
        provider: &ImageProvider,
        deployment: &ChatDeployment,
        reply: &Json,
        operation: &str,
    ) -> ImageParams {
        let call_type = if operation == EDIT {
            self.edit_headers(deployment);
            CallType::AimageEdit
        } else {
            CallType::AimageGeneration
        };
        let params = mem::take(&mut self.image.optional_params);
        let headers = &self.image.hidden.additional_headers;
        let mut price = headers
            .get(RESPONSE_COST_HEADER)
            .or_else(|| self.additional.get(RESPONSE_COST_HEADER))
            .and_then(reported_cost);
        let mut hidden = self.success_metadata();
        let model = &deployment.litellm_model;
        if model.starts_with("openrouter/") || operation == EDIT && model.starts_with("gemini/") {
            if price.is_none()
                && let Some(server) = provider.server.upgrade()
            {
                let calculated = deployment_cost(&server, deployment, reply, call_type, params);
                price = Box::pin(calculated).await;
            }
            if let Some(amount) = price {
                hidden.insert("response_cost".to_owned(), amount);
            }
        }
        hidden
    }
}

// An OpenRouter edit may fall back to Studio. The generic price policy has no Gemini edit adapter.
fn studio_edit_cost(
    server: &ServerState,
    slot: usize,
    model: &str,
    bill: &CostRequest<'_>,
) -> Option<Decimal> {
    let parts = AnswerParts::read(bill).ok()?;
    let image = parts.completion_args(bill).charge.response.image;
    let ImageResponseView::Image(response) = image.response else {
        return None;
    };
    let service = server.cost_service.service.as_ref().ok()?;
    let lookup = service.lookup.load();
    let sections = &server.config.sections;
    let prices = &sections.deployment_pricing_params;
    let entry = sections.quality_router.deployments.get(slot);
    let row = prices.configured_prices(slot, entry.and_then(|rate| rate.input_cost_per_token))?;
    let rates = transcode(&row).ok()?;
    let provider = bill.custom_llm_provider;
    let info = resolve_image_model_info(model, provider, Some(&rates), &lookup).ok()?;
    if let Some(ImageUsageView::Image(usage)) = &response.usage {
        let request = ImageUsageCostRequest {
            model,
            custom_llm_provider: provider,
            model_info: Some(&info),
            usage,
            moment: Utc::now(),
        };
        if let Some(cost) = image_usage_cost(&request, &lookup, &service.database).ok()? {
            return Some(cost);
        }
    }
    flat_image_cost(Some(&info), response.image_count).ok()
}

async fn deployment_cost(
    server: &ServerState,
    deployment: &ChatDeployment,
    reply: &Json,
    call_type: CallType,
    params: ImageParams,
) -> Option<Json> {
    let (provider, model) = deployment.litellm_model.split_once('/')?;
    let slot = ImageProvider::deployment_slot(server, deployment)?;
    let hidden = IndexMap::from([(
        CUSTOM_LLM_PROVIDER.to_owned(),
        Json::Text(provider.to_owned()),
    )]);
    let view = ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Image,
        model: None,
        usage: BillingUsage::Absent,
        service_tier: None,
        hidden_params: Some(&hidden),
    });
    // Borrow the response for billing so inline images stay in the single body owned by the route.
    let inputs = CostInputs::new(params, Json::Null, view);
    let empty = IndexMap::new();
    let mut bill = cost_request(deployment, &hidden, &inputs, &empty, call_type);
    bill.body = Some(reply);
    let amount = match (provider, call_type) {
        ("openrouter", _) => calculate(server, slot, bill).await?.amount,
        ("gemini", CallType::AimageEdit) => studio_edit_cost(server, slot, model, &bill)?,
        _other => return None,
    };
    Some(decimal_json(amount))
}

fn reported_cost(value: &Json) -> Option<Json> {
    match value {
        Json::Number(cost) => Some(Json::Number(cost.clone())),
        Json::Text(text) => {
            let cost = cost_value(&JsonValue::String(text.clone()))?.normalize();
            // LiteLLM converts the gateway cost to a float but preserves the provider header verbatim.
            let number = if cost.is_integer() {
                format!("{cost}.0")
            } else {
                cost.to_string()
            };
            number.parse().ok().map(Json::Number)
        }
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}
