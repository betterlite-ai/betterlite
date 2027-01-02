mod collections;
mod schema;
mod values;

use self::schema::{Model, Rule};
use super::BodyError;
use super::{CONFIG_FIELD, Error, Json, JsonObject, PreviewError, document::SectionError};
use crate::router_preview_validation::MAX_BYTES;
use betterlite_core::api::response_synthetic_events::chunks::payload_bytes;
use serde::Serialize;
use std::borrow::Cow;

macro_rules! reasons {
    ($($kind:ident => ($wire:literal, $message:literal)),+ $(,)?) => {
        #[derive(Debug, Copy, Clone, PartialEq, Eq)]
        pub enum Kind { $($kind),+ }
        impl Kind {
            #[must_use]
            pub const fn at<Path>(self, loc: Path) -> Issue<Path> {
                match self { $(Self::$kind => Issue { kind: $wire, loc, msg: Cow::Borrowed($message) }),+ }
            }
        }
    };
}

reasons! {
    Short => ("string_too_short", "String should have at least 1 character"),
    Long => ("string_too_long", "String exceeds the allowed length"),
    Pattern => ("string_pattern_mismatch", "Invalid calibration version"),
    Literal => ("literal_error", "Input is not an allowed value"),
    Empty => ("too_short", "List should have at least 1 item after validation, not 0"),
    Missing => ("missing", "Field required"),
    Positive => ("greater_than", "Input should be greater than 0"),
    Minimum => ("greater_than_equal", "Input is below the allowed minimum"),
    Maximum => ("less_than_equal", "Input exceeds the allowed maximum"),
    Extra => ("extra_forbidden", "Extra inputs are not permitted"),
    Value => ("value_error", "Invalid classifier settings"),
    Below => ("less_than", "Input should be less than 1"),
    Excess => ("too_long", "Too many items after validation"),
    Choice => ("enum", "Unknown choice"),
    Model => ("model_type", "Input should be a model object"),
    Null => ("none_required", "Input should be null"),
    Text => ("string_type", "Input should be a string"),
    Float => ("float_type", "Input should be a number"),
    Finite => ("finite_number", "Input should be finite"),
    Integer => ("int_type", "Input should be an integer"),
    Fraction => ("int_from_float", "Input should have no fractional part"),
    Boolean => ("bool_type", "Input should be a boolean"),
    List => ("list_type", "Input should be a list"),
    Tuple => ("tuple_type", "Input should be a tuple"),
    Mapping => ("dict_type", "Input should be an object"),
    Name => ("string_pattern_mismatch", "Invalid dimension name"),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum LocPart {
    Field(String),
    Index(usize),
}

#[derive(Debug, Serialize)]
pub struct Issue<Path = Vec<LocPart>> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: Path,
    pub msg: Cow<'static, str>,
}

struct Collector {
    path: Vec<LocPart>,
    issues: Vec<Issue>,
    count: usize,
    bytes: usize,
}

impl Collector {
    fn record(&mut self, kind: Option<Kind>) {
        let Some(reason) = kind else {
            return;
        };
        // Keep counting invalid elements even if a later length error may replace them all.
        self.count = self.count.saturating_add(1);
        if self.bytes > MAX_BYTES {
            return;
        }
        let size = payload_bytes(&reason.at(&self.path));
        let separator = usize::from(!self.issues.is_empty());
        self.bytes = self.bytes.saturating_add(size).saturating_add(separator);
        if self.bytes <= MAX_BYTES {
            self.issues.push(reason.at(self.path.clone()));
        }
    }

    fn field(&mut self, name: &str, kind: Kind) {
        self.path.push(LocPart::Field(name.to_owned()));
        self.record(Some(kind));
        let _field = self.path.pop();
    }

    fn model(&mut self, model: Model, value: &Json) {
        let Json::Object(row) = value else {
            self.record(Some(Kind::Model));
            return;
        };
        let start = self.count;
        for &(key, rule) in model.fields() {
            let input = row.get(key);
            if input.is_none() && !matches!(rule, Rule::Required(_)) {
                continue;
            }
            self.path.push(LocPart::Field(key.to_owned()));
            let issue = input.map_or(Some(Kind::Missing), |arg| self.check(model, rule, key, arg));
            self.record(issue);
            let _field = self.path.pop();
        }
        if matches!(model, Model::Weights) {
            values::weights(self, row);
        }
        if model.strict() {
            for name in row
                .keys()
                .filter(|name| !model.fields().iter().any(|(key, _)| *key == name.as_str()))
            {
                self.field(name, Kind::Extra);
            }
        }
        // A failed sibling cannot suppress this model's after-validator.
        if start == self.count && values::invalid(model, row) {
            self.record(Some(Kind::Value));
        }
    }

    fn check(&mut self, model: Model, rule: Rule, key: &str, value: &Json) -> Option<Kind> {
        match rule {
            Rule::Nested(child) => self.model(child, value),
            Rule::Union(Model::Compaction, ..)
                if matches!(value, Json::Bool(false) | Json::Null) => {}
            Rule::Union(Model::Artifact, ..)
                if super::text(Some(value)) == Some("ultrafeedback") => {}
            Rule::Union(child, branch, literal) => self.union(value, child, branch, literal),
            Rule::Dictionary => return collections::mapping(self, key, value),
            Rule::Rows(_) | Rule::List | Rule::Strings | Rule::Matchers => {
                return collections::sequence(self, rule, model, value);
            }
            Rule::Maybe(_) | Rule::Null if matches!(value, Json::Null) => {}
            Rule::Null => return Some(Kind::Null),
            Rule::Text => return values::string(model, key, value),
            Rule::Choice(validator) => return values::choice(validator, value),
            Rule::Boolean => return (!matches!(value, Json::Bool(_))).then_some(Kind::Boolean),
            Rule::Literal(choices) => {
                let valid = super::text(Some(value)).is_some_and(|item| choices.contains(&item));
                return (!valid).then_some(Kind::Literal);
            }
            Rule::Number(kind, low, high) => return values::numeric(value, kind, low, high),
            Rule::Maybe(inner) | Rule::Required(inner) => {
                return self.check(model, *inner, key, value);
            }
        }
        None
    }

    fn union(&mut self, value: &Json, model: Model, branch: &str, alternative: &str) {
        let start = self.count;
        self.path.push(LocPart::Field(branch.to_owned()));
        self.model(model, value);
        let _branch = self.path.pop();
        if self.count != start {
            self.field(alternative, Kind::Literal);
        }
    }
}

pub(super) fn finish(config: &Json, failures: Vec<SectionError>) -> Result<(), Error> {
    let mut collector = Collector {
        path: Vec::from(["body", CONFIG_FIELD].map(|key| LocPart::Field(key.to_owned()))),
        issues: Vec::new(),
        count: 0,
        bytes: r#"{"detail":[]}"#.len(),
    };
    if let Json::Object(row) = config {
        collections::tiers(&mut collector, row);
    }
    if collector.count == 0 {
        collector.model(Model::Router, config);
    }
    if collector.bytes > MAX_BYTES {
        return Err(Error::Invalid(PreviewError::TooLarge));
    }
    let mut sources = failures.into_iter();
    let source = sources
        .next()
        .map(|first| Box::new(Error::Sections(Box::new(first), sources.collect())));
    if source.is_some() && collector.issues.is_empty() {
        collector.record(Some(Kind::Value));
    }
    if collector.issues.is_empty() {
        return Ok(());
    }
    Err(Error::Fields(collector.issues, source))
}

pub(super) fn combine(
    message: Option<BodyError>,
    config: Result<(), Error>,
    empty_id: bool,
) -> Result<(), Error> {
    if !empty_id && message.is_none() {
        return config;
    }
    let field = |key| Vec::from(["body", key].map(|name| LocPart::Field(name.to_owned())));
    let (mut issues, source) = match config {
        Ok(()) => (Vec::new(), None),
        Err(Error::Fields(rows, cause)) => (rows, cause),
        Err(error @ Error::Invalid(_)) => return Err(error),
        Err(error) => {
            let root = Kind::Value.at(field(CONFIG_FIELD));
            (vec![root], Some(Box::new(error)))
        }
    };
    if let Some(invalid) = message {
        let mut issue = Kind::Value.at(field("messages"));
        issue.msg = Cow::Owned(invalid.to_string());
        issues.insert(0, issue);
    }
    if empty_id {
        issues.push(Kind::Short.at(field("saved_model_id")));
    }
    if payload_bytes(&issues).saturating_add(r#"{"detail":}"#.len()) > MAX_BYTES {
        return Err(Error::Invalid(PreviewError::TooLarge));
    }
    Err(Error::Fields(issues, source))
}
