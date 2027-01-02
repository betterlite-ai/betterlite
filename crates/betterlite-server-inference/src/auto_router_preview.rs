pub mod constraints;
pub mod decision;
pub mod document;
pub mod saved;

use self::decision::DecisionError as Error;
use crate::router_preview_validation::{self, error::PreviewError};
use betterlite_config::sections::{
    self,
    llm_classifier::ClassifierType,
    tier_definitions::{Config, TierModelEntry, TierParam},
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_router::complexity_config::keys::COMPLEXITY_ROUTER_CONFIG_KEYS as ROUTER_KEYS;
use betterlite_router::tier_definitions::{checks::TierChecks, model::TierSet};
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, text};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    #[serde(skip_serializing)]
    pub prompt: Option<String>,
    pub messages: Option<Vec<JsonObject>>,
    pub system: Option<System>,
    pub tools: Option<Vec<JsonObject>>,
    #[serde(skip)]
    pub body: JsonObject,
    #[serde(skip)]
    pub solver: Option<Box<Solver>>,
    #[serde(skip)]
    pub jev: Option<Box<sections::jev_classifier::Config>>,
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

#[derive(Debug)]
pub struct Solver {
    pub classifier: sections::llm_classifier::Config,
    pub capability: Option<sections::capability_forecast::Config>,
    pub v2: Option<sections::two_solver_classifier::Config>,
}

fn project(rows: &mut [JsonObject]) -> Result<(), BodyError> {
    for (index, fields) in rows.iter_mut().enumerate() {
        let issue = |reason: &str| {
            BodyError::value_error(&["body", "messages"], format!("messages[{index}] {reason}"))
        };
        let role = text(fields.get("role")).unwrap_or_default();
        if role.trim().is_empty() {
            return Err(issue("needs a non-empty string role"));
        }
        let known = ["user", "assistant", "system", "developer", "tool"];
        if !known.contains(&role) {
            fields.insert("role".to_owned(), Json::Text("function".to_owned()));
        }
        fields.retain(|key, value| {
            matches!(key.as_str(), "role" | "content")
                || key == "tool_call_id" && matches!(value, Json::Text(_))
        });
        match fields.get_mut("content") {
            None | Some(Json::Null | Json::Text(_)) => {}
            Some(Json::List(parts)) => {
                parts.retain(
                    |part| matches!(part, Json::Object(block) if text(block.get("type")).is_some()),
                );
            }
            Some(Json::Bool(_) | Json::Number(_) | Json::Object(_)) => {
                return Err(issue("content must be a string, a list of blocks, or null"));
            }
        }
    }
    Ok(())
}

impl Request {
    pub fn validate(&mut self, policy: fn(&mut Self) -> Result<(), Error>) -> Result<(), Error> {
        let config = self.check().and_then(|()| policy(self));
        self.body = transcode(self).map_err(Error::Messages)?;
        let message = project(self.messages.as_deref_mut().unwrap_or_default()).err();
        constraints::combine(message, config, self.saved_model_id.as_deref() == Some(""))?;
        let blank = self.prompt.as_deref().map(str::trim) == Some("");
        let empty = self.messages.as_ref().is_some_and(Vec::is_empty);
        if blank || empty || self.prompt.is_some() == self.messages.is_some() {
            let reason = "provide exactly one non-empty prompt or message list".to_owned();
            let issue = BodyError::value_error(&["body"], reason);
            return Err(Error::Invalid(PreviewError::Body(issue)));
        }
        if let Some(prompt) = self.prompt.take() {
            let row = [
                ("role".to_owned(), Json::Text("user".to_owned())),
                ("content".to_owned(), Json::Text(prompt)),
            ];
            self.messages = Some(vec![JsonObject::from(row)]);
            self.body
                .insert("messages".to_owned(), transcode(&self.messages)?);
        }
        Ok(())
    }

    #[must_use]
    pub fn fields(&self) -> JsonObject {
        self.config
            .iter()
            .map(|(key, value)| (key.clone(), Json::from(value.clone())))
            .collect()
    }
    #[must_use]
    pub fn parameters(&self) -> JsonObject {
        let model = Json::Text("auto_router/complexity_router".to_owned());
        let config = (CONFIG_FIELD.to_owned(), Json::Object(self.fields()));
        JsonObject::from([("model".to_owned(), model), config])
    }

    fn check(&mut self) -> Result<(), Error> {
        let solver = document::validate(self)?;
        self.config
            .retain(|_, value| !matches!(value, TierParam::Value(Json::Null)));
        merge_params(&mut self.config)?;
        let kind = solver.classifier.classifier_type;
        if !router_preview_validation::validate(self.fields()).valid
            || kind == ClassifierType::Custom
            || (kind == ClassifierType::Capability) != solver.capability.is_some()
            || (kind == ClassifierType::LlmV2) != solver.v2.is_some()
        {
            return Err(Error::InvalidConfig);
        }
        self.solver =
            (solver.v2.is_some() || solver.capability.is_some()).then(|| Box::new(solver));
        Ok(())
    }
}

pub fn pools(config: &Settings) -> Result<TierSet, Error> {
    let declared: Config = transcode(config)?;
    let mut checks = TierChecks::default();
    if let Some(kind) = config.get("classifier_type") {
        checks.classifier_type = transcode(kind)?;
    }
    let choice = config.get("fallback_tier").cloned().map(Json::from);
    checks.fallback_tier = text(choice.as_ref()).map(str::trim);
    Ok(TierSet::resolve(&declared, &checks)?)
}

fn merge_params(config: &mut Settings) -> Result<(), Error> {
    let Some(overrides) = config.shift_remove("tier_model_configs") else {
        return Ok(());
    };
    let mut entries: BTreeMap<String, Vec<TierModelEntry>> = transcode(&overrides)?;
    // Resolve duplicate names before expanding parameters.
    let set = pools(config)?;
    if !config.contains_key("tiers") {
        let opts = entries.values().flatten();
        let mut keys = opts.flat_map(|entry| entry.litellm_params.keys());
        if keys.any(|key| ROUTER_KEYS.contains(&key.as_str())) {
            return Err(Error::InvalidConfig);
        }
    }
    let mut tiers = Settings::new();
    for (tier, pool) in set.pools {
        let options = entries.remove(&tier).unwrap_or_default();
        let pairs = options
            .into_iter()
            .map(|row| (row.model_name, row.litellm_params));
        let mut params = BTreeMap::from_iter(pairs);
        let models = pool.models().iter().map(|entry| TierModelEntry {
            model_name: entry.model_name.clone(),
            litellm_params: params
                .remove(&entry.model_name)
                .unwrap_or_else(|| entry.params.clone()),
        });
        tiers.insert(tier, transcode(&models.collect::<Vec<_>>())?);
    }
    config.insert("tiers".to_owned(), TierParam::Object(tiers));
    Ok(())
}

mod tests;
