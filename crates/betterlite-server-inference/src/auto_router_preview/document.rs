use super::{CONFIG_FIELD, Error, Json, PreviewError, Request, Solver, constraints, transcode};
use betterlite_config::{
    loader::{ConfigError, EnvironmentLookup},
    sections::{self, Section, llm_classifier::Raw},
};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum SectionError {
    #[error("Invalid section structure")]
    Decode(#[source] serde_path_to_error::Error<serde_json::Error>),
    #[error("Invalid section settings")]
    Config(#[source] ConfigError),
}

pub(super) fn validate(request: &mut Request) -> Result<Solver, Error> {
    let params = request.parameters();
    let config = params.get(CONFIG_FIELD).ok_or(Error::WrongKind)?;
    let row = BTreeMap::from([("litellm_params", &params)]);
    let input = BTreeMap::from([("model_list", [row])]);
    let document = Document {
        bytes: serde_json::to_vec(&input).map_err(PreviewError::Json)?,
        failures: Vec::new(),
    };
    document.validate(request, config)
}

struct Document {
    bytes: Vec<u8>,
    failures: Vec<SectionError>,
}
impl EnvironmentLookup for Document {
    fn lookup(&self, name: &str) -> Option<String> {
        Some(format!("os.environ/{name}"))
    }
}
macro_rules! validate_sections {
    ($doc:ident: $($name:ident),+) => { $($doc.section::<sections::$name::Raw>();)+ };
}
impl Document {
    fn validate(mut self, request: &mut Request, config: &Json) -> Result<Solver, Error> {
        validate_sections! {self: classifier_context, classifier_message_text, complexity_config,
        router_compaction, routing_plugins, custom_dimensions}
        let mut jev = self.section::<sections::jev_classifier::Raw>();
        self.section::<sections::complexity_sessions::Raw>();
        let mut turns = self.section::<sections::complexity_turn_overrides::Raw>();
        validate_sections! {self: complexity_scoring, complexity_adaptive_placement,
        complexity_placement, complexity_placement_gates, context_placement, cache_cost_routing,
        tier_artifact_predictor}
        let mut cap = self.section::<sections::capability_forecast::Raw>();
        let mut v2 = self.section::<sections::two_solver_classifier::Raw>();
        let mut classifiers = self.section::<Raw>().deployments;
        constraints::finish(config, self.failures)?;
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
        let decoded =
            serde_path_to_error::deserialize::<_, S>(&mut reader).map_err(SectionError::Decode);
        let settings = decoded.and_then(|raw| raw.convert(self).map_err(SectionError::Config));
        settings.unwrap_or_else(|error| {
            self.failures.push(error);
            S::Settings::default()
        })
    }
}
