pub mod constraints;
pub mod decision;
pub mod saved;

use self::{
    constraints::{Issue, Kind},
    decision::DecisionError as Error,
};
use crate::router_preview_validation::{self, error::PreviewError};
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
use betterlite_server_management::list_api::problem::LocPart;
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
        let keys = ["role", "content", "tool_call_id"];
        fields.retain(|key, _| keys.contains(&key.as_str()));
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

pub fn route_probe(bytes: &[u8]) -> Result<Request, Error> {
    let mut request: Request = router_preview_validation::parse(bytes)?;
    if request.saved_model_id.as_deref() == Some("") {
        let id = vec![LocPart::Field("saved_model_id".to_owned())];
        return Err(Error::Fields(vec![(id, Kind::Short)]));
    }
    let blank = request.prompt.as_deref().map(str::trim) == Some("");
    let empty = request.messages.as_ref().is_some_and(Vec::is_empty);
    if blank || empty || request.prompt.is_some() == request.messages.is_some() {
        let reason = "provide exactly one non-empty prompt or message list".to_owned();
        let issue = BodyError::value_error(&["body"], reason);
        return Err(Error::Invalid(PreviewError::Body(issue)));
    }
    if let Some(prompt) = request.prompt.take() {
        let row = [
            ("role".to_owned(), Json::Text("user".to_owned())),
            ("content".to_owned(), Json::Text(prompt)),
        ];
        request.messages = Some(vec![JsonObject::from(row)]);
    }
    request.body = transcode(&request).map_err(Error::Messages)?;
    project(request.messages.as_deref_mut().unwrap_or_default()).map_err(PreviewError::Body)?;
    request.check()?;
    Ok(request)
}

struct Document {
    bytes: Vec<u8>,
    issues: Vec<Issue>,
}
impl EnvironmentLookup for Document {
    fn lookup(&self, name: &str) -> Option<String> {
        Some(format!("os.environ/{name}"))
    }
}
impl Document {
    fn validate(mut self, request: &mut Request) -> Result<Solver, Error> {
        self.section::<sections::classifier_context::Raw>();
        self.section::<sections::classifier_message_text::Raw>();
        self.section::<sections::complexity_config::Raw>();
        self.section::<sections::router_compaction::Raw>();
        self.section::<sections::routing_plugins::Raw>();
        self.section::<sections::custom_dimensions::Raw>();
        let mut jev = self.section::<sections::jev_classifier::Raw>();
        self.section::<sections::complexity_sessions::Raw>();
        let mut turns = self.section::<sections::complexity_turn_overrides::Raw>();
        self.section::<sections::complexity_scoring::Raw>();
        self.section::<sections::complexity_adaptive_placement::Raw>();
        self.section::<sections::complexity_placement::Raw>();
        self.section::<sections::complexity_placement_gates::Raw>();
        self.section::<sections::context_placement::Raw>();
        self.section::<sections::cache_cost_routing::Raw>();
        self.section::<sections::tier_artifact_predictor::Raw>();
        let mut cap = self.section::<sections::capability_forecast::Raw>();
        let mut v2 = self.section::<sections::two_solver_classifier::Raw>();
        let mut classifiers = self.section::<Raw>().deployments;
        constraints::finish(self.issues)?;
        request.jev = jev.deployments.pop().flatten().map(Box::new);
        let first = turns.deployments.pop().flatten();
        if let Some(rules) = first.and_then(|row| row.keyword_tier_rules) {
            let mut rows = Vec::new();
            for rule in rules {
                let words = transcode(&rule.keywords)?;
                let pair = [("tier", Json::Text(rule.tier)), ("keywords", words)];
                rows.push(BTreeMap::from(pair));
            }
            let key = "keyword_tier_rules".to_owned();
            request.config.insert(key, transcode(&rows)?);
        }
        Ok(Solver {
            classifier: classifiers.pop().flatten().unwrap_or_default(),
            capability: cap.deployments.pop().flatten(),
            v2: v2.deployments.pop().flatten(),
        })
    }
    fn section<S>(&mut self) -> S::Settings
    where
        S: Section,
        S::Settings: Default,
    {
        let mut reader = serde_json::Deserializer::from_slice(&self.bytes);
        let decoded: Result<S, _> = serde_path_to_error::deserialize(&mut reader);
        let location = match decoded {
            Ok(raw) => match raw.convert(self) {
                Ok(settings) => return settings,
                Err(source) => constraints::section(&source),
            },
            Err(source) => constraints::decode(source.path()),
        };
        // Several sections read the same fields. Keep the more specific model issue.
        if !self.issues.iter().any(|(path, _)| {
            path.starts_with(&location) || location.starts_with(path) && path.len() > 1
        }) {
            let kind = match location.last() {
                Some(LocPart::Field(key)) if key == "timeout_seconds" => Kind::Positive,
                _ => Kind::Value,
            };
            self.issues.push((location, kind));
        }
        S::Settings::default()
    }
}

impl Request {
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
        let config = &mut self.config;
        config.retain(|_, value| !matches!(value, TierParam::Value(Json::Null)));
        let plugins = ["plugins", "classifier_plugin"];
        if let Some(field) = plugins.into_iter().find(|name| config.contains_key(*name)) {
            return Err(Error::Invalid(PreviewError::Plugin(field)));
        }
        merge_params(config)?;
        let params = self.parameters();
        let issues = constraints::collect(&params);
        let row = BTreeMap::from([("litellm_params", params)]);
        let input = BTreeMap::from([("model_list", [row])]);
        let bytes = serde_json::to_vec(&input).map_err(PreviewError::Json)?;
        let document = Document { bytes, issues };
        let solver = document.validate(self)?;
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
    let mut entries: BTreeMap<String, Vec<TierModelEntry>> =
        transcode(&overrides).map_err(Error::Tier)?;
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
        let mut params = BTreeMap::from_iter(
            options
                .into_iter()
                .map(|entry| (entry.model_name, entry.litellm_params)),
        );
        let mut models = Vec::new();
        for entry in pool.models() {
            let fields = params.remove(&entry.model_name);
            models.push(TierModelEntry {
                model_name: entry.model_name.clone(),
                litellm_params: fields.unwrap_or_else(|| entry.params.clone()),
            });
        }
        tiers.insert(tier, transcode(&models)?);
    }
    config.insert("tiers".to_owned(), TierParam::Object(tiers));
    Ok(())
}

mod tests;
