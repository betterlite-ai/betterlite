mod values;

use super::{CONFIG_FIELD, Error, Json, JsonObject, ROUTER_KEYS, document::SectionError};
use betterlite_config::loader::ConfigError;
use betterlite_server_management::list_api::problem::LocPart;
use serde_path_to_error::{Path, Segment};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Kind {
    Value,
    Short,
    Long,
    Pattern,
    Literal,
    Missing,
    Empty,
    Extra,
    Positive,
    Minimum,
    Maximum,
}

pub type Issue = (Vec<LocPart>, Kind);

const CAP: &str = "capability_classifier_config";
const V2: &str = "llm_v2_config";
const LLM: &str = "classifier_llm_config";
const JEV: &str = "jev_classifier_config";
const RULES: &str = "keyword_tier_rules";

#[derive(Clone, Copy)]
enum Model {
    Router,
    Capability,
    Calibration,
    Joint,
    JointCalibration,
    Probability,
    Classifier,
    Vision,
    Jev,
    Keyword,
}

const JOINT_FIELDS: &[&str] = &[
    "efficient_tier",
    "capable_tier",
    "efficient_profile",
    "capable_profile",
    "harness",
    "efficient_profile_preset",
    "capable_profile_preset",
    "harness_preset",
    "max_quality_gap",
    "max_output_tokens",
    "response_format",
    "calibration",
];

impl Model {
    const fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Router => &ROUTER_KEYS,
            Self::Capability => &[
                "efficient_tier",
                "capable_tier",
                "base_threshold",
                "threshold_step",
                "max_output_tokens",
                "calibration",
                "response_format",
            ],
            Self::Calibration => &["version", "slope", "intercept"],
            Self::Joint => JOINT_FIELDS,
            Self::JointCalibration => &["version", "prompt_version", "efficient", "capable"],
            Self::Probability => &["slope", "intercept"],
            Self::Classifier => &[
                "model",
                "vision",
                "reasoning_effort",
                "timeout_ms",
                "circuit_breaker_enabled",
                "circuit_breaker_cooldown_seconds",
                "classification_rubric",
                "system_prompt",
            ],
            Self::Vision => &["enabled", "max_images"],
            Self::Jev => &[
                "deployment_name",
                "model",
                "api_key",
                "api_base",
                "timeout_ms",
                "instructions",
                "circuit_breaker_enabled",
                "circuit_breaker_cooldown_seconds",
            ],
            Self::Keyword => &["keywords", "tier"],
        }
    }

    fn required(self, key: &str) -> bool {
        matches!(
            (self, key),
            (
                Self::Capability,
                "efficient_tier" | "capable_tier" | "base_threshold"
            ) | (Self::Joint, "max_quality_gap")
                | (Self::Classifier, "model")
                | (
                    Self::Calibration | Self::JointCalibration | Self::Probability | Self::Keyword,
                    _
                )
        )
    }

    fn collect(self, row: &JsonObject, path: &mut Vec<LocPart>, issues: &mut Vec<Issue>) {
        let start = issues.len();
        for &key in self.fields() {
            let value = row.get(key);
            if value.is_none() && !self.required(key) {
                continue;
            }
            path.push(LocPart::Field(key.to_owned()));
            let issue = value.map_or(Some(Kind::Missing), |input| {
                self.check(key, input, path, issues)
            });
            if let Some(kind) = issue {
                issues.push((path.clone(), kind));
            }
            let _field = path.pop();
        }
        if !matches!(
            self,
            Self::Router | Self::Classifier | Self::Vision | Self::Keyword
        ) {
            for name in row
                .keys()
                .filter(|name| !self.fields().contains(&name.as_str()))
            {
                path.push(LocPart::Field(name.clone()));
                issues.push((path.clone(), Kind::Extra));
                let _field = path.pop();
            }
        }
        // Pydantic runs an after-validator only when all fields of this model passed.
        if start == issues.len() && values::invalid(self, row) {
            issues.push((path.clone(), Kind::Value));
        }
    }

    fn child(self, key: &str) -> Option<Self> {
        Some(match (self, key) {
            (Self::Router, CAP) => Self::Capability,
            (Self::Router, V2) => Self::Joint,
            (Self::Router, LLM) => Self::Classifier,
            (Self::Router, JEV) => Self::Jev,
            (Self::Classifier, "vision") => Self::Vision,
            (Self::Capability, "calibration") => Self::Calibration,
            (Self::Joint, "calibration") => Self::JointCalibration,
            (Self::JointCalibration, "efficient" | "capable") => Self::Probability,
            _ => return None,
        })
    }

    fn check(
        self,
        key: &str,
        value: &Json,
        path: &mut Vec<LocPart>,
        issues: &mut Vec<Issue>,
    ) -> Option<Kind> {
        match (self, key, value) {
            (Self::Router, RULES, Json::List(rows)) => {
                keywords(rows, path, issues);
            }
            (Self::Keyword, "keywords", Json::List(words)) if words.is_empty() => {
                return Some(Kind::Empty);
            }
            (_, _, Json::Object(child)) => {
                let model = self.child(key)?;
                model.collect(child, path, issues);
            }
            _ => return values::scalar(self, key, value),
        }
        None
    }
}

fn keywords(rows: &[Json], path: &mut Vec<LocPart>, issues: &mut Vec<Issue>) {
    for (index, item) in rows.iter().enumerate() {
        if let Json::Object(rule) = item {
            path.push(LocPart::Index(index));
            Model::Keyword.collect(rule, path, issues);
            let _field = path.pop();
        }
    }
}

pub(super) fn collect(params: &JsonObject) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut path = vec![LocPart::Field(CONFIG_FIELD.to_owned())];
    if let Some(Json::Object(config)) = params.get(CONFIG_FIELD) {
        Model::Router.collect(config, &mut path, &mut issues);
    }
    issues
}

pub(super) fn decode(path: &Path) -> Vec<LocPart> {
    let mut loc = vec![LocPart::Field(CONFIG_FIELD.to_owned())];
    // Skip only the deployment envelope inserted for the section loader.
    for part in path.iter().skip(4) {
        match part {
            Segment::Seq { index } => loc.push(LocPart::Index(*index)),
            Segment::Map { key } | Segment::Enum { variant: key } => {
                loc.push(LocPart::Field(key.clone()));
            }
            Segment::Unknown => {}
        }
    }
    loc
}

pub(super) fn section(source: &ConfigError) -> Vec<LocPart> {
    let mut loc = vec![LocPart::Field(CONFIG_FIELD.to_owned())];
    let (ConfigError::InvalidScalar { path, .. }
    | ConfigError::InvalidFloat { path, .. }
    | ConfigError::InvalidInteger { path, .. }) = source
    else {
        return loc;
    };
    let Some((_, name)) = path.split_once("complexity_router_config.") else {
        return loc;
    };
    if matches!(name, LLM | JEV) {
        return loc;
    }
    let Some((field, child)) = name.split_once('.') else {
        loc.push(LocPart::Field(name.to_owned()));
        return loc;
    };
    loc.push(LocPart::Field(field.to_owned()));
    if let Some(member) = child.strip_prefix("vision.").filter(|_| field == LLM) {
        loc.push(LocPart::Field("vision".to_owned()));
        loc.push(LocPart::Field(member.to_owned()));
    } else if matches!(field, RULES | "reminder_markers" | "custom_dimensions") {
        let (position, member) = child.split_once('.').unwrap_or((child, ""));
        if let Ok(index) = position.parse() {
            loc.push(LocPart::Index(index));
        }
        if !matches!(member, "" | "keywords") {
            loc.push(LocPart::Field(member.to_owned()));
        }
    } else {
        loc.push(LocPart::Field(child.to_owned()));
    }
    loc
}

pub(super) fn finish(mut issues: Vec<Issue>, failures: Vec<SectionError>) -> Result<(), Error> {
    if issues.len() > 1 {
        issues.retain(|(path, _)| path.len() > 1);
        // Keep extra keys in input order after each model's declared fields.
        issues.sort_by_cached_key(order);
    }
    let mut sources = failures.into_iter();
    if let Some(first) = sources.next() {
        return Err(Error::Sections {
            issues,
            source: Box::new(first),
            related: sources.collect(),
        });
    }
    if issues.is_empty() {
        return Ok(());
    }
    Err(Error::Fields(issues))
}

fn order((path, _): &Issue) -> Vec<usize> {
    let mut model = Some(Model::Router);
    let mut positions = Vec::with_capacity(path.len());
    for part in path.iter().skip(1) {
        match part {
            LocPart::Index(index) => positions.push(*index),
            LocPart::Field(key) => {
                let Some(parent) = model else {
                    break;
                };
                let rank = parent
                    .fields()
                    .iter()
                    .position(|name| *name == key.as_str());
                positions.push(rank.unwrap_or(usize::MAX));
                model = parent.child(key);
            }
        }
    }
    positions
}
