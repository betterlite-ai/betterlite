use std::sync::Arc;

use betterlite_config::sections::router_weights::Weights;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::{Json as Field, Object};
use betterlite_router::lar1_routing::metadata::Lar1Metadata;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::request::RequestFacts as Facts;
use betterlite_router::static_eligibility::tokens::{TokenPayload, count_request_tokens};
use betterlite_router::tag_matchers::tokens::strip_routing_prefix;
use betterlite_router::tag_routing::request::{metadata_variable_name, tags_from_request_kwargs};
use betterlite_router_ports::proxy_router::pre_call_inputs::RouterTokenCounter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use pyo3::PyErr;
use serde::Deserialize;

use super::{NativeErrorPayload, encode, invalid, native};
use crate::completion::setup::runtime_config;
use crate::responses::session::SessionState as Session;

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
    #[serde(flatten)]
    pub(super) prompt: Object,
}

impl Options {
    pub(super) fn prefix(&mut self, prefix: &str) {
        let name = metadata_variable_name(&self.prompt);
        let tags = tags_from_request_kwargs(Some(&self.prompt), Some(name));
        if let Some(Field::Object(fields)) = self.prompt.get_mut(name) {
            let (rewritten, _) = strip_routing_prefix(&tags, prefix);
            let tagged = rewritten.into_iter().map(Field::Text).collect();
            fields.insert("tags".to_owned(), Field::List(tagged));
        }
    }

    pub(super) fn team(&self) -> Option<&str> {
        ["metadata", "litellm_metadata"].iter().find_map(|name| {
            let fields = self.prompt.get(*name)?.as_object()?;
            fields
                .get("user_api_key_team_id")?
                .as_str()
                .filter(|id| !id.is_empty())
        })
    }

    pub(super) fn metadata(&self) -> Result<Lar1Metadata, PyErr> {
        let fields = self.prompt.get("metadata").and_then(Field::as_object);
        let lar1 = fields.and_then(|metadata| metadata.get("lar1"));
        let bytes = lar1.map(serde_json::to_vec).transpose().map_err(invalid)?;
        let metadata = bytes.as_deref().map(Lar1Metadata::from_request_metadata);
        Ok(metadata.unwrap_or_default())
    }

    pub(super) fn inputs(&mut self, messages: Option<Vec<Json>>, input: Option<Json>) -> Facts {
        Facts {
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

pub(super) async fn count(session: &Session, facts: &Facts) -> Result<Option<usize>, PyErr> {
    if facts.input.is_none() && facts.messages.is_none() {
        return Ok(None);
    }
    let payload = TokenPayload {
        messages: facts.messages.as_deref(),
        input: facts.input.as_ref(),
        instructions: facts.instructions.as_deref(),
        system: facts.system.as_ref(),
        tools: &facts.tools,
        tool_calls: &session.tool_calls,
    };
    let client = Arc::new(session.client.clone());
    let counter = runtime_counter(&runtime_config(), &client, &session.catalog).map_err(invalid)?;
    let tokens = RouterTokenCounter {
        counter: Arc::new(counter),
    };
    let counted = count_request_tokens(&payload, &tokens).await;
    counted.map(Some).map_err(invalid)
}

pub(super) fn routing_error(model: &str, error: &RoutingError) -> PyErr {
    let (kind, status) = if let RoutingError::NoDeployment(limit) = error {
        let group = &limit.model;
        let time = limit.cooldown_time;
        let checks = limit.enable_pre_call_checks;
        let details = (group, time, checks, &limit.cooldown_list, &limit.model_ids);
        return match encode(&details) {
            Ok(text) => native(NativeErrorPayload::plain("RouterRateLimitError", text)),
            Err(failure) => failure,
        };
    } else if let RoutingError::Eligibility(EligibilityError::Blocked { .. }) = error {
        ("ServiceUnavailableError", 503)
    } else if let RoutingError::Catalog(_) | RoutingError::TagRouting(_) = error {
        ("BadRequestError", 400)
    } else {
        return invalid(error);
    };
    let mut payload = NativeErrorPayload::plain(kind, error.to_string());
    payload.model = Some(model.to_owned());
    payload.status_code = Some(status);
    native(payload)
}
