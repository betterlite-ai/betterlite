#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_router::bandit_math::sampler::{QualitySampler, ScriptedSampler};
use betterlite_router::semantic_router::service::{CallerContext, RouteEmbedder};
use betterlite_router::strategy_registration::complexity::ComplexityDeclaration;
use betterlite_router::strategy_registration::declarations::{Marker, declarations};
use betterlite_router::strategy_registration::registry::Registries;
use betterlite_router::strategy_registration::{Ports, StrategyRegistration};
use betterlite_router::tier_definitions::checks::ClassifierKind;
use rstest::rstest;
use tempfile::NamedTempFile;
use tracing::Level;
use tracing::subscriber::with_default;

use super::pending_classifier::pending_classifier;
use super::register_configured;

mod live_strategies;

struct Embedder;

impl RouteEmbedder for Embedder {
    type Error = io::Error;

    fn embed_documents(
        &self,
        _model: &str,
        _texts: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        ready(Ok(Vec::new()))
    }

    fn embed_query(
        &self,
        _model: &str,
        _text: String,
        _raw_text: &str,
        _caller: &CallerContext,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        ready(Ok(Vec::new()))
    }
}

fn sampler() -> QualitySampler {
    QualitySampler::Scripted(Box::new(ScriptedSampler {
        samples: Vec::new(),
        position: 0,
    }))
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn classified_router(kind: &str) -> String {
    let settings = if kind == "jev" {
        "jev_classifier_config: {}"
    } else {
        "classifier_llm_config: {model: judge}"
    };
    format!(
        "model_list:
  - model_name: judged
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {{SIMPLE: small, MEDIUM: middle}}
        classifier_type: {kind}
        {settings}
"
    )
}

fn declaration(kind: &str) -> ComplexityDeclaration {
    let mut declared = declarations(&config(&classified_router(kind))).unwrap();
    let Marker::Complexity(complexity) = declared.markers.remove(0).marker else {
        panic!("the deployment is not a complexity router");
    };
    *complexity
}

#[rstest]
#[case::heuristic("heuristic", false, None)]
#[case::heuristic_with_a_model("heuristic", true, None)]
#[case::heuristic_v2("heuristic_v2", true, None)]
#[case::llm("llm", true, Some(ClassifierKind::Llm))]
#[case::llm_without_a_model("llm", false, Some(ClassifierKind::Llm))]
#[case::llm_v2("llm_v2", false, Some(ClassifierKind::LlmV2))]
#[case::capability("capability", true, Some(ClassifierKind::Capability))]
#[case::jev("jev", false, Some(ClassifierKind::Jev))]
#[case::heuristic_first_with_a_model("heuristic_first", true, Some(ClassifierKind::HeuristicFirst))]
#[case::heuristic_first_without_a_model("heuristic_first", false, None)]
#[case::hybrid_with_a_model("hybrid", true, Some(ClassifierKind::Hybrid))]
#[case::hybrid_without_a_model("hybrid", false, None)]
fn pending_kinds(
    #[case] kind: &str,
    #[case] judged: bool,
    #[case] expected: Option<ClassifierKind>,
) {
    let mut declared = declaration(kind);
    if !judged {
        declared.classifier.classifier_llm_config = None;
    }
    assert_eq!(pending_classifier(&declared), expected);
}

const OTHER_DEPLOYMENTS: &str = "
  - model_name: tiered
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {SIMPLE: small, MEDIUM: middle}
  - model_name: bandit
    litellm_params:
      model: auto_router/adaptive_router
      adaptive_router_config:
        available_models: [small]
  - model_name: small
    litellm_params:
      model: openai/gpt-4o-mini
";

#[rstest]
#[case::llm("llm")]
#[case::jev("jev")]
fn startup_skips_a_pending_classifier_with_one_warning(#[case] kind: &str) {
    let registration = StrategyRegistration {
        ports: Ports {
            embedder: Arc::new(Embedder),
            classifier: None,
            capability: None,
            clock: Arc::new(|| 0.0_f64),
            sampler,
            plugins: BTreeMap::new(),
        },
        published: ArcSwap::from_pointee(Registries::default()),
        writes: Mutex::new(()),
    };
    let mut yaml = classified_router(kind);
    yaml.push_str(OTHER_DEPLOYMENTS);
    let loaded = config(&yaml);
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::WARN)
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    with_default(subscriber, || register_configured(&registration, &loaded)).unwrap();
    let published = registration.published.load_full();
    let complexity: Vec<&String> = published.complexity.entries.keys().collect();
    assert_eq!(complexity, ["tiered"]);
    let adaptive: Vec<&String> = published.adaptive.entries.keys().collect();
    assert_eq!(adaptive, ["bandit"]);
    let output = fs::read_to_string(log.path()).unwrap();
    let warnings: Vec<&str> = output.lines().collect();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("model_name=judged"));
    assert!(warnings[0].contains(&format!("classifier_type={kind}")));
}
