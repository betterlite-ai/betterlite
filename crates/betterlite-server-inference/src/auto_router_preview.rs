pub mod decision;
pub mod saved;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::{
    self, Section,
    llm_classifier::{ClassifierType, Raw},
    tier_definitions::{Config, TierModelEntry, TierParam},
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_router::complexity_config::keys::COMPLEXITY_ROUTER_CONFIG_KEYS as ROUTER_KEYS;
use betterlite_router::tier_definitions::{checks::TierChecks, model::TierSet};
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, object, text};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
        let role = text(fields.get("role")).unwrap_or_default();
        if role.trim().is_empty() {
            return Err(issue("needs a non-empty string role"));
        }
        let known = ["user", "assistant", "system", "developer", "tool"];
        if !known.contains(&role) {
            fields.insert("role".to_owned(), Json::Text("function".to_owned()));
        }
        let keys = ["role", "content", "tool_calls", "tool_call_id"];
        fields.retain(|key, _| keys.contains(&key.as_str()));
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

impl EnvironmentLookup for Document {
    fn lookup(&self, name: &str) -> Option<String> {
        Some(format!("os.environ/{name}"))
    }
}

impl Document {
    fn validate(&self, config: &mut Settings) -> Result<ClassifierType, Error> {
        self.section::<sections::classifier_context::Raw>()?;
        self.section::<sections::classifier_message_text::Raw>()?;
        self.section::<sections::complexity_config::Raw>()?;
        self.section::<sections::router_compaction::Raw>()?;
        self.section::<sections::routing_plugins::Raw>()?;
        self.section::<sections::custom_dimensions::Raw>()?;
        self.section::<sections::jev_classifier::Raw>()?;
        self.section::<sections::complexity_sessions::Raw>()?;
        let mut turns = self.section::<sections::complexity_turn_overrides::Raw>()?;
        let first = turns.deployments.pop().flatten();
        if let Some(rules) = first.and_then(|row| row.keyword_tier_rules) {
            let mut rows = Vec::new();
            for rule in rules {
                let words = transcode(&rule.keywords).map_err(Error::Tier)?;
                let fields = [("tier", Json::Text(rule.tier)), ("keywords", words)];
                rows.push(BTreeMap::from(fields));
            }
            let key = "keyword_tier_rules".to_owned();
            config.insert(key, transcode(&rows).map_err(Error::Tier)?);
        }
        self.section::<sections::complexity_scoring::Raw>()?;
        self.section::<sections::complexity_adaptive_placement::Raw>()?;
        self.section::<sections::complexity_placement::Raw>()?;
        self.section::<sections::complexity_placement_gates::Raw>()?;
        self.section::<sections::context_placement::Raw>()?;
        self.section::<sections::cache_cost_routing::Raw>()?;
        self.section::<sections::tier_artifact_predictor::Raw>()?;
        self.section::<sections::capability_forecast::Raw>()?;
        self.section::<sections::two_solver_classifier::Raw>()?;
        let mut rows = self.section::<Raw>()?.deployments;
        Ok(rows.pop().flatten().unwrap_or_default().classifier_type)
    }

    fn section<S: Section>(&self) -> Result<S::Settings, Error> {
        let mut reader = serde_json::Deserializer::from_slice(&self.input);
        let raw: S = serde_path_to_error::deserialize(&mut reader)?;
        raw.convert(self)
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
        let kind = document.validate(&mut self.config)?;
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
    let mut entries: BTreeMap<String, Vec<TierModelEntry>> =
        transcode(&overrides).map_err(Error::Tier)?;
    let raw = BTreeMap::from([("tiers", config.get("tiers"))]);
    let declared: Config = transcode(&raw).map_err(Error::Tier)?;
    // Reject duplicate names before expanding parameters, even for an otherwise valid pool.
    let set = TierSet::resolve(&declared, &TierChecks::default())?;
    if declared.tier_models.is_none() {
        let opts = entries.values().flatten();
        let mut keys = opts.flat_map(|m| m.litellm_params.keys());
        if keys.any(|key| ROUTER_KEYS.contains(&key.as_str())) {
            let reason = "Misplaced tier parameters".to_owned();
            let issue = BodyError::value_error(&["body", CONFIG_FIELD], reason);
            return Err(Error::Invalid(PreviewError::Body(issue)));
        }
    }
    let mut tiers = Settings::new();
    for (tier, pool) in set.pools {
        let options = entries.remove(&tier).unwrap_or_default();
        let split = |m: TierModelEntry| (m.model_name, m.litellm_params);
        let mut params = BTreeMap::from_iter(options.into_iter().map(split));
        let mut models = Vec::new();
        for m in pool.models() {
            let fields = params.remove(&m.model_name);
            models.push(TierModelEntry {
                model_name: m.model_name.clone(),
                litellm_params: fields.unwrap_or_else(|| m.params.clone()),
            });
        }
        tiers.insert(tier, transcode(&models).map_err(Error::Tier)?);
    }
    config.insert("tiers".to_owned(), TierParam::Object(tiers));
    Ok(())
}

mod tests;
