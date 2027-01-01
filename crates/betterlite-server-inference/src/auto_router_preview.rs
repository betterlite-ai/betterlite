pub mod decision;
pub mod saved;

use betterlite_config::sections::{
    Section, capability_forecast, classifier_context, jev_classifier,
    llm_classifier::{ClassifierType, Raw},
    tier_definitions::{TierModelEntry, TierParam},
    two_solver_classifier,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, object, text};
use indexmap::IndexMap;
use serde::Deserialize;
use std::{collections::BTreeMap, slice};

use crate::router_preview_validation::{self, error::PreviewError};

use decision::DecisionError as Error;

type Settings = IndexMap<String, TierParam>;

fn default_router_name() -> String {
    "auto_router_routing_test".to_owned()
}

#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(flatten)]
    pub body: JsonObject,
    #[serde(skip)]
    pub projection: Vec<JsonObject>,
    #[serde(rename = "complexity_router_config")]
    pub config: Settings,
    #[serde(default = "default_router_name")]
    pub router_name: String,
    pub default_model: Option<String>,
    pub saved_model_id: Option<String>,
    pub team_id: Option<String>,
}

fn wire(body: &mut JsonObject) -> Result<Vec<JsonObject>, BodyError> {
    let fail = |reason: &str| BodyError::value_error(&["body"], reason.to_owned());
    body.retain(|name, value| {
        matches!(name.as_str(), "prompt" | "messages" | "system" | "tools")
            && !matches!(value, Json::Null)
    });
    if let Some(prompt) = body.shift_remove("prompt") {
        if text(Some(&prompt)).is_none_or(|ask| ask.trim().is_empty()) {
            return Err(fail("prompt must not be blank"));
        }
        if body.contains_key("messages") {
            return Err(fail("provide exactly one of prompt or messages"));
        }
        let row = JsonObject::from_iter([
            ("role".to_owned(), Json::Text("user".to_owned())),
            ("content".to_owned(), prompt),
        ]);
        body.insert("messages".to_owned(), Json::List(vec![Json::Object(row)]));
    }
    for (field, value) in &*body {
        match (field.as_str(), value) {
            ("system", Json::Text(_)) | ("messages", Json::List(_)) => {}
            ("system" | "tools", Json::List(items))
                if items.iter().all(|item| matches!(item, Json::Object(_))) => {}
            _ => return Err(fail(field)),
        }
    }
    let Some(Json::List(rows)) = body.get("messages") else {
        return Err(fail("provide exactly one of prompt or messages"));
    };
    if rows.is_empty() {
        return Err(fail("messages must not be empty"));
    }
    project(rows)
}

// The raw mappings remain in the wire body. Only the scoring projection needs chat roles and typed blocks.
fn project(rows: &[Json]) -> Result<Vec<JsonObject>, BodyError> {
    let mut result = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let issue = |reason: &str| {
            BodyError::value_error(&["body", "messages"], format!("messages[{index}] {reason}"))
        };
        let fields = object(Some(row)).ok_or_else(|| issue("must be a mapping"))?;
        let role = text(fields.get("role"))
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| issue("needs a non-empty string role"))?;
        let mut content = fields.get("content").cloned().unwrap_or(Json::Null);
        match &mut content {
            Json::Null | Json::Text(_) => {}
            Json::List(parts) => {
                parts.retain(|p| object(Some(p)).and_then(|b| text(b.get("type"))).is_some())
            }
            Json::Bool(_) | Json::Number(_) | Json::Object(_) => {
                return Err(issue("content must be a string, a list of blocks, or null"));
            }
        }
        if matches!(
            role,
            "user" | "system" | "developer" | "assistant" | "function" | "tool"
        ) {
            result.push(JsonObject::from_iter([
                ("role".to_owned(), Json::Text(role.to_owned())),
                ("content".to_owned(), content),
            ]));
        }
    }
    Ok(result)
}

pub fn route_probe(bytes: &[u8]) -> Result<Request, Error> {
    let mut request: Request = router_preview_validation::parse(bytes)?;
    if request.saved_model_id.as_deref() == Some("") {
        return Err(Error::EmptyId);
    }
    request.projection = wire(&mut request.body).map_err(PreviewError::Body)?;
    request.check()?;
    Ok(request)
}

fn invalid(message: &str) -> PreviewError {
    PreviewError::Body(BodyError::value_error(
        &["body", CONFIG_FIELD],
        message.to_owned(),
    ))
}

fn section<S: Section>(bytes: &[u8]) -> Result<S::Settings, PreviewError> {
    let bad = || invalid("Invalid classifier settings");
    let raw: S = serde_json::from_slice(bytes).map_err(|_error| bad())?;
    raw.convert(&BTreeMap::new()).map_err(|_error| bad())
}

impl Request {
    #[must_use]
    pub fn fields(&self) -> JsonObject {
        self.config
            .clone()
            .into_iter()
            .map(|(name, param)| (name, Json::from(param)))
            .collect()
    }
    #[must_use]
    pub fn parameters(&self) -> JsonObject {
        let model = Json::Text("auto_router/complexity_router".to_owned());
        JsonObject::from_iter([
            ("model".to_owned(), model),
            (CONFIG_FIELD.to_owned(), Json::Object(self.fields())),
        ])
    }

    pub fn prepare(&mut self) {
        self.body
            .insert("metadata".to_owned(), Json::Object(JsonObject::new()));
        let snapshot = JsonObject::from_iter([("body".to_owned(), Json::Null)]);
        self.body
            .insert("proxy_server_request".to_owned(), Json::Object(snapshot));
    }

    fn check(&mut self) -> Result<(), PreviewError> {
        self.config
            .retain(|_, value| !matches!(value, TierParam::Value(Json::Null)));
        for field in ["plugins", "classifier_plugin"] {
            if self.config.contains_key(field) {
                return Err(PreviewError::Plugin(field));
            }
        }
        if let Some(error) = router_preview_validation::validate(self.fields()).error {
            return Err(invalid(&error));
        }
        let params = BTreeMap::from([(CONFIG_FIELD, &self.config)]);
        let row = BTreeMap::from([("litellm_params", params)]);
        let input = BTreeMap::from([("model_list", [row])]);
        let encoded = serde_json::to_vec(&input)?;
        let parsed = section::<Raw>(&encoded)?;
        section::<classifier_context::Raw>(&encoded)?;
        section::<jev_classifier::Raw>(&encoded)?;
        section::<capability_forecast::Raw>(&encoded)?;
        section::<two_solver_classifier::Raw>(&encoded)?;
        let Some(settings) = parsed.deployments.into_iter().flatten().next() else {
            return Err(invalid("Missing classifier settings"));
        };
        let config = &mut self.config;
        let kind = settings.classifier_type;
        if kind == ClassifierType::Custom
            || (kind == ClassifierType::Capability)
                != config.contains_key("capability_classifier_config")
            || (kind == ClassifierType::LlmV2) != config.contains_key("llm_v2_config")
        {
            return Err(invalid("Classifier settings do not match classifier_type"));
        }
        merge_params(config)
    }
}

fn merge_params(config: &mut Settings) -> Result<(), PreviewError> {
    let Some(overrides) = config.shift_remove("tier_model_configs") else {
        return Ok(());
    };
    let entries: BTreeMap<String, Vec<TierModelEntry>> =
        transcode(&overrides).map_err(|_error| invalid("Invalid tier_model_configs"))?;
    let Some(TierParam::Object(tiers)) = config.get_mut("tiers") else {
        return Ok(());
    };
    for (tier, pool) in tiers {
        let Some(options) = entries.get(tier) else {
            continue;
        };
        let by_name: BTreeMap<_, _> = options
            .iter()
            .map(|row| (row.model_name.as_str(), row))
            .collect();
        let models = if let TierParam::List(items) = pool {
            items.as_mut_slice()
        } else {
            slice::from_mut(pool)
        };
        for model in models {
            let item = Json::from(model.clone());
            let name = object(Some(&item))
                .and_then(|row| text(row.get("model_name")))
                .or_else(|| text(Some(&item)));
            if let Some(entry) = name.and_then(|key| by_name.get(key)) {
                *model = transcode(entry).map_err(|_error| invalid("Invalid tier parameters"))?;
            }
        }
    }
    Ok(())
}

mod tests;
