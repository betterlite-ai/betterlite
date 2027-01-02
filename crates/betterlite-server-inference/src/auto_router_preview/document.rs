use super::{
    Error, Json, Kind, LocPart, PreviewError, Request, Solver,
    constraints::{self, Issue},
    transcode,
};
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
    let issues = constraints::collect(&params);
    let row = BTreeMap::from([("litellm_params", params)]);
    let input = BTreeMap::from([("model_list", [row])]);
    let bytes = serde_json::to_vec(&input).map_err(PreviewError::Json)?;
    let document = Document {
        bytes,
        issues,
        failures: Vec::new(),
    };
    document.validate(request)
}

struct Document {
    bytes: Vec<u8>,
    issues: Vec<Issue>,
    failures: Vec<SectionError>,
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
        constraints::finish(self.issues, self.failures)?;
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
        let failure = match decoded {
            Ok(raw) => match raw.convert(self) {
                Ok(settings) => return settings,
                Err(source) => SectionError::Config(source),
            },
            Err(source) => SectionError::Decode(source),
        };
        let location = match &failure {
            SectionError::Config(source) => constraints::section(source),
            SectionError::Decode(source) => constraints::decode(source.path()),
        };
        self.failures.push(failure);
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
