use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::strategy_registration::registry::Retired;
use betterlite_config::sections::semantic_router as semantic_section;
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::{complexity, declared, key, load, quality_default, register, registration, slots};
use crate::jev_classifier::service::JevClassifierService;
use crate::strategy_registration::Release;
use crate::strategy_registration::complexity::gateway::{
    GatewayClassifiers, GatewayError, GatewayInputs, SolverClassifier,
};
use crate::strategy_registration::declarations::{Marker, MarkerDeployment, QualityDeclaration};
use crate::strategy_registration::error::RegistrationError;
use crate::tier_definitions::checks::ClassifierKind;

mod prompts;

const QUALITY: &str = "model_list:\n  - model_name: quality\n    litellm_params:\n      model: auto_router/quality_router\n      quality_router_config: {available_models: [], default_model: fallback}\n";
const ROUTES: &str = r#"{"routes": [{"name": "code", "utterances": ["write a function"]}]}"#;

fn quality(model_name: &str, tags: &[&str], default_model: Option<&str>) -> MarkerDeployment {
    MarkerDeployment {
        key: key(model_name, tags),
        model: "auto_router/quality_router".to_owned(),
        marker: Marker::Quality(QualityDeclaration {
            config: None,
            default_model: default_model.map(str::to_owned),
        }),
    }
}

fn error_name(error: &RegistrationError) -> String {
    match error {
        RegistrationError::Duplicate {
            label,
            model_name,
            tags,
        } => {
            format!("duplicate {label} {model_name} {tags:?}")
        }
        RegistrationError::MissingRouteConfig => "route config".to_owned(),
        RegistrationError::MissingRouteDefault => "route default".to_owned(),
        RegistrationError::MissingEmbeddingModel => "embedding model".to_owned(),
        RegistrationError::MissingComplexityDefault => "complexity default".to_owned(),
        RegistrationError::FallbackWithoutDefault => "fallback default".to_owned(),
        RegistrationError::MissingClassifierModel { kind } => format!("model {}", kind.name()),
        RegistrationError::ClassifierUnavailable { kind } => format!("unavailable {}", kind.name()),
        RegistrationError::MissingQualityDefault => "quality default".to_owned(),
        RegistrationError::MissingAdaptiveConfig => "adaptive config".to_owned(),
        RegistrationError::RouteIndex(_) => "route index".to_owned(),
        RegistrationError::ComplexityConfig(_) => "complexity config".to_owned(),
        RegistrationError::CapabilityConfig(_) => "capability config".to_owned(),
        RegistrationError::Predictor(_)
        | RegistrationError::Placement(_)
        | RegistrationError::Scoring(_)
        | RegistrationError::Classifier(_)
        | RegistrationError::TwoSolver(_)
        | RegistrationError::SolverSettings(_)
        | RegistrationError::JevSettings(_)
        | RegistrationError::Gateway { .. }
        | RegistrationError::Capability(_)
        | RegistrationError::Forecast(_)
        | RegistrationError::Quality(_)
        | RegistrationError::AdaptiveConfig(_)
        | RegistrationError::Adaptive(_)
        | RegistrationError::Wire { .. } => error.to_string(),
    }
}

#[rstest]
#[case::nothing_set(None, None, None, None, "route config")]
#[case::config_but_no_default(None, Some(ROUTES), None, Some("embedder"), "route default")]
#[case::no_embedding_model(None, Some(ROUTES), Some("fallback"), None, "embedding model")]
#[case::missing_route_file(
    Some("missing-routes.json"),
    None,
    Some("fallback"),
    Some("embedder"),
    "route index"
)]
fn auto_router_required_keys(
    #[case] path: Option<&str>,
    #[case] inline: Option<&str>,
    #[case] default_model: Option<&str>,
    #[case] embedding_model: Option<&str>,
    #[case] expected: &str,
) {
    let deployment = MarkerDeployment {
        key: key("semantic", &[]),
        model: "auto_router/semantic".to_owned(),
        marker: Marker::Semantic(semantic_section::Deployment {
            config_path: path.map(PathBuf::from),
            config_json: inline.map(str::to_owned),
            default_model: default_model.map(str::to_owned),
            embedding_model: embedding_model.map(str::to_owned),
            max_input_chars: None,
        }),
    };
    let facts = load("model_list: []\n").facts;
    let error = register(&registration(false), &deployment, &facts).unwrap_err();
    assert_eq!(error_name(&error), expected);
}

#[rstest]
#[case::unconfigured_without_default(
    "        tiers: {SIMPLE: small, MEDIUM: middle}\n",
    false,
    None,
    "complexity default"
)]
#[case::default_model_fallback_empty(
    "        classifier_fallback: default_model\n",
    true,
    Some(""),
    "fallback default"
)]
#[case::llm_without_completion(
    "        classifier_type: llm\n        classifier_llm_config: {model: judge}\n",
    true,
    None,
    "unavailable llm"
)]
#[case::llm_v2_not_built(
    "        classifier_type: llm_v2\n        classifier_llm_config: {model: judge}\n",
    true,
    None,
    "unavailable llm_v2"
)]
#[case::capability_without_completion(
    "        classifier_type: capability\n        classifier_llm_config: {model: judge}\n        capability_classifier_config: {efficient_tier: SIMPLE, capable_tier: COMPLEX, base_threshold: 0.5}\n",
    true,
    None,
    "unavailable capability"
)]
#[case::capability_config_on_heuristic(
    "        capability_classifier_config: {efficient_tier: SIMPLE, capable_tier: COMPLEX, base_threshold: 0.5}\n",
    true,
    None,
    "capability config"
)]
#[case::capability_rejects_prompt(
    "        classifier_type: capability\n        classifier_llm_config: {model: judge, system_prompt: override}\n        capability_classifier_config: {efficient_tier: SIMPLE, capable_tier: COMPLEX, base_threshold: 0.5}\n",
    true,
    None,
    "capability config"
)]
#[case::stall_with_user_turn(
    "        stall_escalation_enabled: true\n        classification_mode: user_turn\n",
    true,
    None,
    "complexity config"
)]
fn complexity_construction_errors(
    #[case] config: &str,
    #[case] configured: bool,
    #[case] explicit: Option<&str>,
    #[case] expected: &str,
) {
    let (mut deployment, facts) = complexity(config);
    declared(&mut deployment).configured = configured;
    declared(&mut deployment).default_model = explicit.map(str::to_owned);
    let error = register(&registration(false), &deployment, &facts).unwrap_err();
    assert_eq!(error_name(&error), expected);
}

#[rstest]
#[case::default_model_fallback_with_default(
    "        classifier_fallback: default_model\n",
    Some("chosen")
)]
#[case::heuristic_fallback_empty_default("        classifier_type: heuristic\n", Some(""))]
#[case::stall_alone("        stall_escalation_enabled: true\n", None)]
fn complexity_construction_accepts(#[case] config: &str, #[case] explicit: Option<&str>) {
    let (mut deployment, facts) = complexity(config);
    declared(&mut deployment).default_model = explicit.map(str::to_owned);
    register(&registration(false), &deployment, &facts).unwrap();
}

#[test]
fn hybrid_without_model() {
    let (mut deployment, facts) = complexity(
        "        classifier_type: hybrid\n        hybrid_boundary_margin: 0.1\n        classifier_llm_config: {model: judge}\n",
    );
    declared(&mut deployment).classifier.classifier_llm_config = None;
    let error = register(&registration(true), &deployment, &facts).unwrap_err();
    assert_eq!(error_name(&error), "model hybrid");
}

#[test]
fn slots_are_model_name_and_ordered_tags() {
    let facts = load("model_list: []\n").facts;
    let registration = registration(false);
    let insert = |tags: &[&str], model: &str| {
        register(&registration, &quality("q", tags, Some(model)), &facts)
    };
    insert(&["a", "b"], "one").unwrap();
    let error = insert(&["a", "b"], "two").unwrap_err();
    assert_eq!(
        error_name(&error),
        r#"duplicate Quality-router q ["a", "b"]"#
    );
    insert(&["b", "a"], "two").unwrap();
    insert(&[], "three").unwrap();
    let release = |tags: &[&str]| {
        let slot = key("q", tags);
        drop(registration.release(&Release {
            model: "auto_router/quality_router",
            key: &slot,
        }));
        slots(&registration.published.load_full().quality)
    };
    assert_eq!(release(&["a", "b"]), [key("q", &["b", "a"]), key("q", &[])]);
    assert_eq!(release(&["b", "a"]), [key("q", &[])]);
    assert_eq!(release(&[]), []);
    let published = registration.published.load_full();
    assert!(published.quality.entries.is_empty());
}

#[test]
fn a_failed_upsert_keeps_the_published_router() {
    let declared_set = load(QUALITY);
    let registration = registration(false);
    let deployment = &declared_set.markers[0];
    register(&registration, deployment, &declared_set.facts).unwrap();
    let before = registration.published.load_full();
    let previous = Release {
        model: &deployment.model,
        key: &deployment.key,
    };
    let edited = quality("quality", &[], None);
    let error = registration
        .upsert(Some(&previous), &edited, &declared_set.facts)
        .unwrap_err();
    assert_eq!(error_name(&error), "quality default");
    assert!(Arc::ptr_eq(&before, &registration.published.load_full()));
    assert_eq!(quality_default(&registration, "quality"), "fallback");
}

#[test]
fn a_regular_deployment_never_releases_a_router() {
    let declared_set = load(QUALITY);
    let registration = registration(false);
    let deployment = &declared_set.markers[0];
    register(&registration, deployment, &declared_set.facts).unwrap();
    let retired = registration.release(&Release {
        model: "openai/gpt-4o",
        key: &deployment.key,
    });
    assert!(retired.tasks.is_empty());
    let after = registration.published.load_full();
    assert_eq!(slots(&after.quality), [key("quality", &[])]);
}

#[test]
fn adaptive_finalize_is_idempotent_and_needs_a_config() {
    let adaptive = "model_list:\n  - model_name: bandit\n    litellm_params:\n      model: auto_router/adaptive_router\n      adaptive_router_config: {available_models: [small]}\n  - model_name: small\n    litellm_params: {model: openai/gpt-4o-mini}\n";
    let declared_set = load(adaptive);
    let registration = registration(false);
    registration
        .finalize_adaptive(&declared_set.markers, &declared_set.facts)
        .unwrap();
    let current =
        || Arc::clone(&registration.published.load_full().adaptive.entries["bandit"][0].strategy);
    let first = current();
    registration
        .finalize_adaptive(&declared_set.markers, &declared_set.facts)
        .unwrap();
    assert!(Arc::ptr_eq(&first, &current()));
    let bare = MarkerDeployment {
        key: key("bare", &[]),
        model: "auto_router/adaptive_router".to_owned(),
        marker: Marker::Adaptive(None),
    };
    let previous = &declared_set.markers[0];
    let release = Release {
        model: &previous.model,
        key: &previous.key,
    };
    let error = registration
        .upsert(Some(&release), &bare, &declared_set.facts)
        .unwrap_err();
    assert_eq!(error_name(&error), "adaptive config");
    assert!(Arc::ptr_eq(&first, &current()));
    register(&registration, &bare, &declared_set.facts).unwrap();
    let missing = registration
        .finalize_adaptive(&[bare], &declared_set.facts)
        .unwrap_err();
    assert_eq!(error_name(&missing), "adaptive config");
}

#[tokio::test]
async fn retirement_waits_for_tasks() {
    let tracker = TaskTracker::new();
    let pending = tracker.token();
    let retired = Retired {
        tasks: vec![tracker.clone()],
    };
    let mut drain = Box::pin(retired.drained());
    assert!(drain.as_mut().now_or_never().is_none());
    assert!(tracker.is_closed());
    drop(pending);
    drain.await;
}

// a gateway that records the section its kind reads, so the test sees which builder ran over which config
#[derive(Default)]
struct NamingGateway {
    seen: Mutex<Vec<String>>,
}

impl NamingGateway {
    fn record(&self, kind: ClassifierKind, section: Option<&str>) -> RegistrationError {
        self.seen
            .lock()
            .unwrap()
            .push(section.unwrap_or_default().to_owned());
        RegistrationError::Gateway {
            kind,
            source: GatewayError::StateGone,
        }
    }
}

impl GatewayClassifiers for NamingGateway {
    fn llm_v2(&self, inputs: GatewayInputs<'_>) -> Result<SolverClassifier, RegistrationError> {
        let solver = inputs.declared.two_solver.as_ref();
        Err(self.record(
            ClassifierKind::LlmV2,
            solver.map(|config| config.capable_tier.as_str()),
        ))
    }

    fn jev(&self, inputs: GatewayInputs<'_>) -> Result<JevClassifierService, RegistrationError> {
        let jev = inputs.declared.jev.as_ref();
        Err(self.record(ClassifierKind::Jev, jev.map(|config| config.model.as_str())))
    }
}

// _validate_llm_v2 refuses llm_v2_config on any other classifier_type before a client is built
#[rstest]
#[case::llm_v2(
    "        classifier_type: llm_v2\n        classifier_llm_config: {model: judge}\n        llm_v2_config: {max_quality_gap: 0.25}\n        tiers: {SIMPLE: small, REASONING: large}\n",
    "classifier_type llm_v2 cannot be built: the server state is gone",
    &["REASONING"]
)]
#[case::jev(
    "        classifier_type: jev\n        jev_classifier_config: {model: jev-next, api_key: typesafe-key}\n",
    "classifier_type jev cannot be built: the server state is gone",
    &["jev-next"]
)]
#[case::jev_with_llm_v2_config(
    "        classifier_type: jev\n        jev_classifier_config: {model: jev-next, api_key: typesafe-key}\n        llm_v2_config: {max_quality_gap: 0.25}\n",
    "llm_v2_config requires classifier_type llm_v2",
    &[]
)]
fn gateway_builds_each_kind_over_its_section(
    #[case] config: &str,
    #[case] expected: &str,
    #[case] seen: &[&str],
) {
    let (deployment, facts) = complexity(config);
    let gateway = Arc::new(NamingGateway::default());
    let mut gated = registration(false);
    let port: Arc<dyn GatewayClassifiers> = Arc::<NamingGateway>::clone(&gateway);
    gated.ports.gateway = Some(port);
    let error = register(&gated, &deployment, &facts).unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert_eq!(*gateway.seen.lock().unwrap(), seen);
}
