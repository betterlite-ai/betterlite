pub mod decision;
pub mod saved;

use betterlite_config::sections::{
    self, Section,
    llm_classifier::{ClassifierType, Raw},
    tier_definitions::{Config, TierModelEntry, TierParam},
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_router::tier_definitions::{checks::TierChecks, model::TierSet};
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, object, text};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, slice};

use self::decision::DecisionError as Error;
use crate::router_preview_validation::{self, error::PreviewError};

type Settings = IndexMap<String, TierParam>;

fn default_router_name() -> String {
    "auto_router_routing_test".to_owned()
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum System {
    Text(String),
    Blocks(Vec<JsonObject>),
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Deserialize, Serialize)]
pub struct Request {
    pub prompt: Option<String>,
    pub messages: Option<Vec<JsonObject>>,
    pub system: Option<System>,
    pub tools: Option<Vec<JsonObject>>,
    #[serde(skip)]
    pub body: JsonObject,
    #[serde(rename = "complexity_router_config", skip_serializing)]
    pub config: Settings,
    #[serde(default = "default_router_name", skip_serializing)]
    pub router_name: String,
    #[serde(skip_serializing)]
    pub default_model: Option<String>,
    #[serde(skip_serializing)]
    pub saved_model_id: Option<String>,
    #[serde(skip_serializing)]
    pub team_id: Option<String>,
}

fn project(rows: &mut [JsonObject]) -> Result<(), BodyError> {
    for (index, fields) in rows.iter_mut().enumerate() {
        let issue = |reason: &str| {
            BodyError::value_error(&["body", "messages"], format!("messages[{index}] {reason}"))
        };
        if text(fields.get("role")).is_none_or(|role| role.trim().is_empty()) {
            return Err(issue("needs a non-empty string role"));
        }
        fields.retain(|name, _| matches!(name.as_str(), "role" | "content"));
        match fields.get_mut("content") {
            None | Some(Json::Null | Json::Text(_)) => {}
            Some(Json::List(parts)) => {
                parts.retain(|p| object(Some(p)).and_then(|b| text(b.get("type"))).is_some())
            }
            Some(Json::Bool(_) | Json::Number(_) | Json::Object(_)) => {
                return Err(issue("content must be a string, a list of blocks, or null"));
            }
        }
    }
    Ok(())
}

pub fn route_probe(bytes: &[u8]) -> Result<Request, Error> {
    let mut request: Request = router_preview_validation::parse(bytes)?;
    if request.saved_model_id.as_deref() == Some("") {
        return Err(Error::EmptyId);
    }
    let fail = |reason: &str| {
        let issue = BodyError::value_error(&["body"], reason.to_owned());
        Err(Error::Invalid(PreviewError::Body(issue)))
    };
    if request.prompt.is_some() == request.messages.is_some() {
        return fail("provide exactly one of prompt or messages");
    }
    if let Some(prompt) = request.prompt.take() {
        if prompt.trim().is_empty() {
            return fail("prompt must not be blank");
        }
        let row = [
            ("role".to_owned(), Json::Text("user".to_owned())),
            ("content".to_owned(), Json::Text(prompt)),
        ];
        request.messages = Some(vec![JsonObject::from(row)]);
    }
    request.body = transcode(&request).map_err(Error::Messages)?;
    let rows = request.messages.as_deref_mut().unwrap_or_default();
    if rows.is_empty() {
        return fail("messages must not be empty");
    }
    project(rows).map_err(PreviewError::Body)?;
    request.check()?;
    Ok(request)
}

struct Document {
    input: Vec<u8>,
    negative_threshold: bool,
}

impl Document {
    fn validate(&self) -> Result<ClassifierType, Error> {
        self.section::<sections::classifier_context::Raw>()?;
        self.section::<sections::classifier_message_text::Raw>()?;
        self.section::<sections::complexity_config::Raw>()?;
        self.section::<sections::router_compaction::Raw>()?;
        self.section::<sections::routing_plugins::Raw>()?;
        self.section::<sections::custom_dimensions::Raw>()?;
        self.section::<sections::jev_classifier::Raw>()?;
        self.section::<sections::capability_forecast::Raw>()?;
        self.section::<sections::two_solver_classifier::Raw>()?;
        self.section::<sections::complexity_sessions::Raw>()?;
        self.section::<sections::complexity_turn_overrides::Raw>()?;
        self.section::<sections::complexity_scoring::Raw>()?;
        self.section::<sections::complexity_adaptive_placement::Raw>()?;
        self.section::<sections::complexity_placement::Raw>()?;
        self.section::<sections::complexity_placement_gates::Raw>()?;
        self.section::<sections::context_placement::Raw>()?;
        self.section::<sections::cache_cost_routing::Raw>()?;
        self.section::<sections::tier_artifact_predictor::Raw>()?;
        let mut rows = self.section::<Raw>()?.deployments;
        Ok(rows.pop().flatten().unwrap_or_default().classifier_type)
    }

    fn section<S: Section>(&self) -> Result<S::Settings, Error> {
        let mut reader = serde_json::Deserializer::from_slice(&self.input);
        let raw: S = serde_path_to_error::deserialize(&mut reader)?;
        raw.convert(&BTreeMap::new())
            .map_err(|source| Error::Section(Box::new(source), self.negative_threshold))
    }
}

impl Request {
    #[must_use]
    pub fn fields(&self) -> JsonObject {
        self.config
            .iter()
            .map(|(k, v)| (k.clone(), Json::from(v.clone())))
            .collect()
    }
    #[must_use]
    pub fn parameters(&self) -> JsonObject {
        let model = Json::Text("auto_router/complexity_router".to_owned());
        let config = (CONFIG_FIELD.to_owned(), Json::Object(self.fields()));
        JsonObject::from([("model".to_owned(), model), config])
    }

    pub fn prepare(&mut self) {
        let body = &mut self.body;
        body.insert("metadata".to_owned(), Json::Object(JsonObject::new()));
        let snapshot = JsonObject::from([("body".to_owned(), Json::Null)]);
        body.insert("proxy_server_request".to_owned(), Json::Object(snapshot));
    }

    fn check(&mut self) -> Result<(), Error> {
        self.config
            .retain(|_, value| !matches!(value, TierParam::Value(Json::Null)));
        for field in ["plugins", "classifier_plugin"] {
            if self.config.contains_key(field) {
                return Err(Error::Invalid(PreviewError::Plugin(field)));
            }
        }
        let fail = |message| {
            let issue = BodyError::value_error(&["body", CONFIG_FIELD], message);
            Err(Error::Invalid(PreviewError::Body(issue)))
        };
        merge_params(&mut self.config)?;
        let row = BTreeMap::from([("litellm_params", self.parameters())]);
        let input = BTreeMap::from([("model_list", [row])]);
        let document = Document {
            input: serde_json::to_vec(&input).map_err(PreviewError::Json)?,
            negative_threshold: matches!(self.config.get("match_threshold"),Some(TierParam::Number(n)) if n.as_f64().is_some_and(f64::is_sign_negative)),
        };
        let kind = document.validate()?;
        if let Some(error) = router_preview_validation::validate(self.fields()).error {
            return fail(error);
        }
        let has = |field: &str| self.config.contains_key(field);
        if kind == ClassifierType::Custom
            || (kind == ClassifierType::Capability) != has("capability_classifier_config")
            || (kind == ClassifierType::LlmV2) != has("llm_v2_config")
        {
            return fail("Classifier settings do not match classifier_type".to_owned());
        }
        Ok(())
    }
}

fn merge_params(config: &mut Settings) -> Result<(), Error> {
    let Some(overrides) = config.shift_remove("tier_model_configs") else {
        return Ok(());
    };
    let entries: BTreeMap<String, Vec<TierModelEntry>> =
        transcode(&overrides).map_err(Error::Tier)?;
    if !config.contains_key("tiers") {
        let defaults = TierSet::resolve(&Config::default(), &TierChecks::default())?;
        let mut pools = Settings::new();
        for (tier, pool) in defaults.pools {
            let names: Vec<_> = pool.models().iter().map(|m| &m.model_name).collect();
            pools.insert(tier, transcode(&names).map_err(Error::Tier)?);
        }
        config.insert("tiers".to_owned(), TierParam::Object(pools));
    }
    let Some(TierParam::Object(tiers)) = config.get_mut("tiers") else {
        return Ok(());
    };
    for (tier, pool) in tiers {
        let Some(options) = entries.get(tier) else {
            continue;
        };
        let by_name: BTreeMap<_, _> = options.iter().map(|m| (m.model_name.as_str(), m)).collect();
        let models = if let TierParam::List(list) = pool {
            list.as_mut_slice()
        } else {
            slice::from_mut(pool)
        };
        for model in models {
            let item = Json::from(model.clone());
            let name = object(Some(&item))
                .and_then(|row| text(row.get("model_name")))
                .or_else(|| text(Some(&item)));
            if let Some(entry) = name.and_then(|key| by_name.get(key)) {
                *model = transcode(entry).map_err(Error::Tier)?;
            }
        }
    }
    Ok(())
}

mod tests;
