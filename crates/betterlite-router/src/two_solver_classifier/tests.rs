#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use indexmap::IndexMap;
use rstest::rstest;

use crate::fuse_presets::ProfileText;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use super::config::{Calibration, Config, ProbabilityCalibration, PromptVersion, ResponseFormat};
use super::decision::{Decision, classify};
use super::reply::parse_solver_reply;
use super::validation::RouterInputs;
use super::verdict::Verdict;

mod behaviors;
mod boundaries;

const EFFICIENT_PROFILE: &str = "efficient profile";
const CAPABLE_PROFILE: &str = "capable profile";
const HARNESS_PROFILE: &str = "harness profile";

fn text(value: &str) -> ProfileText {
    ProfileText::try_from(value.to_owned()).unwrap()
}

fn drafting() -> Config {
    Config {
        efficient_tier: "SIMPLE".to_owned(),
        capable_tier: "REASONING".to_owned(),
        efficient_profile: Some(text(EFFICIENT_PROFILE)),
        capable_profile: Some(text(CAPABLE_PROFILE)),
        harness: Some(text(HARNESS_PROFILE)),
        efficient_profile_preset: None,
        capable_profile_preset: None,
        harness_preset: None,
        max_quality_gap: 0.1_f64,
        max_output_tokens: 1024,
        response_format: ResponseFormat::JsonSchema,
        calibration: None,
    }
}

fn configured() -> Config {
    drafting().validate().unwrap()
}

fn calibration(version: &str, efficient: (f64, f64), capable: (f64, f64)) -> Calibration {
    Calibration {
        version: version.to_owned(),
        prompt_version: PromptVersion::LlmV2One,
        efficient: ProbabilityCalibration {
            slope: efficient.0,
            intercept: efficient.1,
        },
        capable: ProbabilityCalibration {
            slope: capable.0,
            intercept: capable.1,
        },
    }
}

fn verdict_json(efficient: &str, capable: &str) -> String {
    format!(
        r#"{{"crux":"the crux","demands":{{"reasoning":"multistep","scope":"coupled","specification":"ambiguous"}},"verification":"partial","forecasts":{{"efficient":{{"likely_failure":"efficient fails","p_solve":{efficient}}},"capable":{{"likely_failure":"capable fails","p_solve":{capable}}}}}}}"#
    )
}

fn parsed(input: &str) -> Verdict {
    parse_solver_reply(input.as_bytes()).unwrap()
}

fn decision(config: &Config, efficient: &str, capable: &str) -> Decision {
    classify(config, parsed(&verdict_json(efficient, capable)))
}

fn number(text: &str) -> f64 {
    text.parse().unwrap()
}

fn chat(role: Role, text: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Text(text.to_owned())),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn part(json: &str) -> ContentPart {
    serde_json::from_str(json).unwrap()
}

fn parts_message(role: Role, parts: Vec<ContentPart>) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Parts(parts)),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn model(name: &str) -> TierModelEntry {
    TierModelEntry {
        model_name: name.to_owned(),
        params: IndexMap::new(),
    }
}

fn pool(names: &[&str]) -> TierPool {
    TierPool::Pool(names.iter().map(|name| model(name)).collect())
}

fn tier_set(simple: &[&str], capable: &[&str], extra: Option<(&str, &[&str])>) -> TierSet {
    let mut pools = BTreeMap::new();
    pools.insert("SIMPLE".to_owned(), pool(simple));
    pools.insert("REASONING".to_owned(), pool(capable));
    if let Some((name, models)) = extra {
        pools.insert(name.to_owned(), pool(models));
    }
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

fn base_tiers() -> TierSet {
    tier_set(&["efficient-model"], &["capable-model"], None)
}

fn inputs<'input>(tiers: &'input TierSet) -> RouterInputs<'input> {
    RouterInputs {
        classifier_type: ClassifierKind::LlmV2,
        classifier_fallback: ClassifierFallback::Heuristic,
        adaptive: false,
        classification_prompt: None,
        classification_examples: None,
        classifier_prompt_override: false,
        tiers,
    }
}

#[rstest]
fn replays_the_solver_json_corpus(#[files("fuzz/corpus/solver_json/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    if name.contains("invalid") {
        let _error = parse_solver_reply(&bytes).unwrap_err();
    } else {
        parse_solver_reply(&bytes).unwrap();
    }
}
