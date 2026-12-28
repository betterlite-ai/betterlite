use betterlite_config::sections::router_weights::Weights;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::lar1_routing::metadata::Lar1Metadata;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::static_eligibility::request::RequestFacts;
use pyo3::PyErr;
use serde::Deserialize;

use super::invalid;

#[derive(Deserialize)]
pub(super) struct Request {
    pub(super) model: String,
    pub(super) messages: Option<Vec<Json>>,
    pub(super) input: Option<Json>,
    pub(super) specific_deployment: Option<bool>,
    pub(super) request_kwargs: Option<Options>,
}

#[derive(Default, Deserialize)]
pub(super) struct Options {
    input: Option<Json>,
    instructions: Option<String>,
    tools: Option<Vec<Json>>,
    system: Option<Json>,
    response_format: Option<Json>,
    allowed_model_region: Option<String>,
    #[serde(rename = "_target_order")]
    order: Option<i64>,
    #[serde(rename = "_router_weights")]
    pub(super) weights: Option<Weights>,
    #[serde(default, rename = "_excluded_deployment_ids")]
    pub(super) excluded: Vec<String>,
    #[serde(default, rename = "_retry_skipped_deployment_ids")]
    pub(super) skipped: Vec<String>,
    pub(super) routing_strategy: Option<String>,
    metadata: Option<JsonObject>,
    litellm_metadata: Option<JsonObject>,
}

impl Options {
    pub(super) fn team(&self) -> Option<&str> {
        self.metadata
            .iter()
            .chain(&self.litellm_metadata)
            .find_map(|fields| text(fields, "user_api_key_team_id").filter(|id| !id.is_empty()))
    }

    pub(super) fn metadata(&self) -> Result<Lar1Metadata, PyErr> {
        let lar1 = self.metadata.as_ref().and_then(|fields| fields.get("lar1"));
        let bytes = lar1.map(serde_json::to_vec).transpose().map_err(invalid)?;
        Ok(bytes
            .as_deref()
            .map_or_else(Lar1Metadata::default, Lar1Metadata::from_request_metadata))
    }

    pub(super) fn inputs(
        &mut self,
        messages: Option<Vec<Json>>,
        input: Option<Json>,
    ) -> RequestFacts {
        RequestFacts {
            messages,
            input: input.or_else(|| self.input.take()),
            instructions: self.instructions.take(),
            tools: self.tools.take().unwrap_or_default(),
            system: self.system.take(),
            response_format: self.response_format.is_some(),
            allowed_model_region: self.allowed_model_region.take(),
            target_order: self.order,
            input_token_count: None,
            compaction_pending: false,
        }
    }
}
