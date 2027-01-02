#![cfg(test)]

use super::{Request, route_probe};
use betterlite_server_inference::auto_router_preview::constraints;
use betterlite_server_inference::auto_router_preview::decision::DecisionError as Error;
use betterlite_server_inference::auto_router_preview::saved;
use betterlite_server_inference::router_preview_validation::{self, error::PreviewError};
use rstest::rstest;
use std::{fs, path::PathBuf};

#[path = "../../../../betterlite-server-inference/src/auto_router_preview/tests.rs"]
mod requests;

#[rstest]
fn replays_the_route_probe_corpus(#[files("fuzz/corpus/route_probe/*")] path: PathBuf) {
    let result = route_probe(&fs::read(&path).unwrap());
    if path.ends_with("auto-router-preview-valid.json") {
        result.unwrap();
        return;
    }
    if path.ends_with("auto-router-preview-invalid.json") {
        result.unwrap_err();
    }
}

#[rstest]
#[case::capability(128, r#""classifier_type":"capability","tiers":{"SIMPLE":"small","COMPLEX":"large"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"threshold_step":0.25,"calibration":{"version":"VERSION","slope":20,"intercept":-20}}"#)]
#[case::llm_v2(512, r#""classifier_type":"llm_v2","tiers":{"SIMPLE":"small","REASONING":"large"},"llm_v2_config":{"efficient_profile":"a","capable_profile":"b","harness":"ok","max_quality_gap":0,"calibration":{"version":" VERSION ","prompt_version":"llm-v2-1","efficient":{"slope":0.01,"intercept":0},"capable":{"slope":1,"intercept":0}}}"#)]
fn auto_router_preview_boundaries(#[case] limit: usize, #[case] settings: &str) {
    let fields = settings.replace("VERSION", &"v".repeat(limit));
    let input = format!(
        r#"{{"prompt":"hi","complexity_router_config":{{"classifier_llm_config":{{"model":"judge"}},{fields}}}}}"#
    );
    route_probe(input.as_bytes()).unwrap();
}
