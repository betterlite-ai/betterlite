use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::decisions::systemone::DecisionsResponse;
use rust_decimal::Decimal;

use super::{
    BTreeMap, Cause, Config, Json, JsonMap, PluginMessages, REQUEST, Scorer, rstest, scoring, tiers,
};
use crate::capability_classifier::call::{CapabilityCall, CapabilityCompletion};
use crate::capability_classifier::service::CapabilityService;
use crate::capability_classifier::settings::{
    LlmSettings as CapabilityLlm, Settings as CapabilitySettings,
};
use crate::capability_forecast::config::{Config as Policy, ResponseFormat};
use crate::classifier_context::images::{ClassifierGate, VisionSettings};
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::response_format::tier_classification_format;
use crate::complexity_pipeline::{Classifier, DefaultPool};
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::jev_classifier::service::{JevClassifierService, JevServiceDeps};
use crate::jev_classifier::settings::{Settings as JevSettings, Transport};
use crate::jev_classifier::transport::{JevCall, JevReply, JevTransport, JevTransportError};
use crate::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use crate::llm_classifier::service::ClassifierService;
use crate::llm_classifier::settings::{LlmSettings, Settings};
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::two_solver_classifier::call::{SolverCall, SolverCompletion};
use crate::two_solver_classifier::config::{
    Config as SolverConfig, ResponseFormat as SolverFormat,
};
use crate::two_solver_classifier::service::TwoSolverService;
use crate::two_solver_classifier::settings::SolverSettings;

const LOW: Tier = Tier::BuiltIn(ComplexityTier::Simple);
const HIGH: Tier = Tier::BuiltIn(ComplexityTier::Reasoning);
const WAIT: Duration = Duration::from_secs(2);

struct Provider;

#[async_trait]
impl JevTransport for Provider {
    async fn call(&self, call: JevCall<'_>) -> Result<JevReply, JevTransportError> {
        let JevCall::Decisions(request) = call else {
            panic!("expected deployment");
        };
        assert_eq!(request.model, "judge");
        let body = r#"{"model":"jev-latest","answers":{"tier":{"type":"choice","choice":"REASONING","confidence":0.9,"probabilities":{"REASONING":0.9}}}}"#;
        let reply: DecisionsResponse = serde_json::from_str(body).unwrap();
        Ok(JevReply::Decisions(Box::new(reply)))
    }
}

#[async_trait]
impl CapabilityCompletion for Provider {
    async fn complete(
        &self,
        call: &CapabilityCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        assert_eq!(call.model, "judge");
        let reply = r#"{"crux":"a small edit","primary_rule":"SUP-1","capability_boundary":"supported","p_solve":0.9}"#;
        Ok(ClassifierReply {
            content: reply.to_owned(),
            cost: Some(Decimal::ONE),
        })
    }
}

#[async_trait]
impl SolverCompletion for Provider {
    async fn complete(&self, call: &SolverCall) -> Result<ClassifierReply, ClassifierCallError> {
        assert_eq!(call.model, "judge");
        Err(ClassifierCallError::Timeout)
    }
}

#[async_trait]
impl ClassifierCompletion for Provider {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        assert_eq!(call.model, "judge");
        Ok(ClassifierReply {
            content: r#"{"tier":"REASONING"}"#.to_owned(),
            cost: Some(Decimal::ONE),
        })
    }
}

fn jev_service() -> JevClassifierService {
    let settings = JevSettings {
        model: "jev-latest".to_owned(),
        instructions: "choose".to_owned(),
        timeout: WAIT,
        circuit_cooldown_seconds: None,
        transport: Transport::Deployment {
            deployment_name: "judge".to_owned(),
        },
        tier_set: tiers(),
        classifier_fallback: ClassifierFallback::Heuristic,
        context: ContextSettings::default(),
        gate: ClassifierGate::DoesNotCallLlm,
        vision: VisionSettings::default(),
    };
    let catalog = ModelCatalog {
        entries: BTreeMap::new(),
        lookup: BTreeMap::new(),
        generalizations: CatalogGeneralizations::default(),
        warnings: Vec::new(),
        revision: None,
        adopted_size: 0,
    };
    let config = Config::resolve(&scoring::Config::default()).unwrap();
    let deps = JevServiceDeps {
        transport: Arc::new(Provider),
        scorer: Scorer::new(config).unwrap(),
        catalog: Arc::new(catalog),
        observer: None,
        clock: Arc::new(|| 0.0_f64),
    };
    JevClassifierService::new(settings, deps)
}

fn capability_service() -> CapabilityService {
    let settings = CapabilitySettings {
        capability: Policy {
            efficient_tier: "SIMPLE".to_owned(),
            capable_tier: "REASONING".to_owned(),
            base_threshold: 0.5_f64,
            threshold_step: 0.1_f64,
            max_output_tokens: 128,
            calibration: None,
            response_format: ResponseFormat::JsonObject,
        },
        llm: CapabilityLlm {
            model: "judge".to_owned(),
            system_prompt: "grade".to_owned(),
            response_format: ResponseFormat::JsonObject,
            reasoning_effort: None,
            timeout: WAIT,
            vision: VisionSettings::default(),
        },
        efficient_tier: LOW,
        capable_tier: HIGH,
        circuit_cooldown_seconds: None,
    };
    CapabilityService::new(settings, Arc::new(Provider), Arc::new(|| 0.0_f64))
}

fn solver_service() -> TwoSolverService {
    let config = SolverConfig {
        efficient_tier: "SIMPLE".to_owned(),
        capable_tier: "REASONING".to_owned(),
        efficient_profile: None,
        capable_profile: None,
        harness: None,
        efficient_profile_preset: None,
        capable_profile_preset: None,
        harness_preset: None,
        max_quality_gap: 0.2_f64,
        max_output_tokens: 128,
        response_format: SolverFormat::JsonObject,
        calibration: None,
    };
    let settings = SolverSettings {
        config,
        efficient_tier: LOW,
        capable_tier: HIGH,
        model: "judge".to_owned(),
        system_prompt: "grade".to_owned(),
        response_format: Json::Object(JsonMap::new()),
        reasoning_effort: None,
        timeout: WAIT,
        circuit_cooldown_seconds: None,
        context: ContextSettings::default(),
        vision: VisionSettings::default(),
        gate: ClassifierGate::CallsLlm,
        turn_off_message_logging: false,
    };
    TwoSolverService::new(settings, Arc::new(Provider), Arc::new(|| 0.0_f64))
}

fn remote(kind: ClassifierKind) -> ClassifierService {
    let config = Config::resolve(&scoring::Config::default()).unwrap();
    let llm = LlmSettings {
        model: "judge".to_owned(),
        system_prompt: "grade".to_owned(),
        response_format: tier_classification_format(&["REASONING"]),
        reasoning_effort: None,
        timeout: WAIT,
    };
    let settings = Settings {
        classifier_type: kind,
        classifier_fallback: ClassifierFallback::Heuristic,
        llm: Some(llm),
        heuristic_first_max_tier: Some(LOW),
        hybrid_boundary_margin: Some(0.0_f64),
        tier_set: tiers(),
        boundaries: config.tier_boundaries,
        context: ContextSettings::default(),
        vision: VisionSettings::default(),
        gate: ClassifierGate::CallsLlm,
        circuit_cooldown_seconds: None,
    };
    ClassifierService::new(
        settings,
        Scorer::new(config).unwrap(),
        Arc::new(Provider),
        Arc::new(|| 0.0_f64),
    )
}

mod complexity_pipeline_behaviors {
    use super::{
        Cause, Classifier, ClassifierKind, Decimal, DefaultPool, HIGH, JsonMap, PluginMessages,
        REQUEST, capability_service, jev_service, remote, rstest, solver_service, tiers,
    };

    #[tokio::test]
    async fn jev_forecast() {
        let service = jev_service();
        let catalog = tiers();
        let pool = DefaultPool {
            tiers: &catalog,
            model: None,
        };
        let answer = Classifier::Jev(&service, pool)
            .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
            .await
            .unwrap();
        assert_eq!(answer.model.as_deref(), Some("typesafe/jev-latest"));
        assert_eq!(answer.classification.tier, HIGH);
        assert!(
            answer
                .forecasts
                .jev_verdict
                .unwrap()
                .probabilities
                .contains_key("REASONING")
        );
    }

    #[tokio::test]
    async fn capability_forecast() {
        let service = capability_service();
        let answer = Classifier::Capability(&service, "judge")
            .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
            .await
            .unwrap();
        assert_eq!(answer.model.as_deref(), Some("judge"));
        assert_eq!(answer.classification.classifier_cost, Some(Decimal::ONE));
        assert_eq!(answer.classification.cause, Cause::CapabilityClassifier);
        assert!(answer.forecasts.capability_forecast.is_some());
    }

    #[tokio::test]
    async fn solver_timeout() {
        let service = solver_service();
        let answer = Classifier::LlmV2(&service, "judge")
            .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
            .await
            .unwrap();
        assert_eq!(answer.model.as_deref(), Some("judge"));
        assert_eq!(answer.classification.cause, Cause::LlmV2Fallback);
        assert_eq!(answer.classification.tier, HIGH);
        assert!(answer.forecasts.llm_v2_forecast.is_none());
    }

    #[rstest]
    #[case::remote(ClassifierKind::Llm, Cause::LlmClassifier, Some("judge"))]
    #[case::early(
        ClassifierKind::HeuristicFirst,
        Cause::HeuristicFirstShortCircuit,
        None
    )]
    #[case::hybrid(ClassifierKind::Hybrid, Cause::HybridShortCircuit, None)]
    #[tokio::test]
    async fn llm(#[case] kind: ClassifierKind, #[case] cause: Cause, #[case] name: Option<&str>) {
        let service = remote(kind);
        let catalog = tiers();
        let pool = DefaultPool {
            tiers: &catalog,
            model: None,
        };
        let answer = Classifier::Llm(&service, "judge", pool)
            .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
            .await
            .unwrap();
        assert_eq!(answer.model.as_deref(), name);
        assert_eq!(answer.classification.cause, cause);
    }
}
