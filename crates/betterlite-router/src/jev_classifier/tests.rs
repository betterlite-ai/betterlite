#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use self::jev_classifier_behaviors::{Reply, ScriptedTransport, deciding_http};
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::jev_classifier as section;
use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::decisions::Json;
use betterlite_models::entry::ModelFields;
use betterlite_models::price_fields::PriceFields;
use betterlite_models::price_fields::nested::{MetadataPricing, ProviderSpecificPricing};
use betterlite_models::price_fields::values::PricingValues;
use betterlite_models::price_fields::values::cache::CachePricing;
use betterlite_models::price_fields::values::input::InputPricing;
use betterlite_models::price_fields::values::other::OtherPricing;
use betterlite_models::price_fields::values::output::OutputPricing;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config as scoring_config;
use crate::llm_classifier::service::ClassifierRequest;
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierDefinition, TierModelEntry, TierPool, TierSet};

use super::service::{JevClassifierService, JevServiceDeps};
use super::settings::{Settings, SettingsInputs};
use super::wire::{ChoiceType, JevChoiceAnswer, JevSystemOneResponse, JevUsage, parse_verdict};

mod jev_classifier_behaviors;
mod jev_classifier_boundaries;
mod jev_classifier_cancellation;

pub(super) const PROMPT: &str = "api";

// a neutral prompt the pinned scorer ranks on its token count alone
pub(super) fn request<'request>(
    prompt: &'request str,
    kwargs: Option<&'request RequestKwargs>,
    encrypted: Option<&'request Json>,
) -> ClassifierRequest<'request> {
    ClassifierRequest {
        prompt,
        system_prompt: Some("answer carefully"),
        request_kwargs: kwargs,
        messages: &[],
        markers: &[],
        encrypted_task: encrypted,
    }
}

// the HTTP branch's settings: an explicit key and base, a 3s timeout and the default breaker
pub(super) fn section_config() -> section::Config {
    section::Config {
        deployment_name: None,
        model: "jev-latest".to_owned(),
        api_key: Some(SecretString::from("sk-config")),
        api_base: Some("https://typesafe.test".to_owned()),
        timeout_ms: 3000,
        instructions: Some("Pick the cheapest tier.".to_owned()),
        circuit_breaker_enabled: true,
        cooldown_seconds: 30.0,
    }
}

pub(super) fn deployment_config(deployment_name: &str) -> section::Config {
    let mut config = section_config();
    config.deployment_name = Some(deployment_name.to_owned());
    config.api_key = None;
    config.api_base = None;
    config
}

pub(super) fn settings(
    classifier: &section::Config,
    tiers: &TierSet,
    classifier_fallback: ClassifierFallback,
) -> Settings {
    let key = SecretString::from("sk-environment");
    Settings::resolve(&SettingsInputs {
        classifier,
        tiers,
        classifier_fallback,
        context: ContextSettings::default(),
        typesafe_api_key: Some(&key),
        typesafe_api_base: Some("https://environment.typesafe"),
    })
    .unwrap()
}

// every built-in tier the test names, each with one model so it can be routed to
pub(super) fn tiers(names: &[&str]) -> TierSet {
    TierSet {
        definitions: None,
        pools: pools(names),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

pub(super) fn pools(names: &[&str]) -> IndexMap<String, TierPool> {
    names
        .iter()
        .map(|name| ((*name).to_owned(), pool()))
        .collect()
}

pub(super) fn pool() -> TierPool {
    TierPool::Single(TierModelEntry {
        model_name: "gpt-4o".to_owned(),
        params: IndexMap::new(),
    })
}

// a custom tier ladder with the descriptions the criteria rubric sends
pub(super) fn custom_tiers(definitions: &[(&str, Option<&str>)]) -> TierSet {
    TierSet {
        definitions: Some(
            definitions
                .iter()
                .map(|(name, description)| TierDefinition {
                    name: (*name).to_owned(),
                    description: description.map(str::to_owned),
                })
                .collect(),
        ),
        pools: pools(
            &definitions
                .iter()
                .map(|(name, _description)| *name)
                .collect::<Vec<_>>(),
        ),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

pub(super) fn scorer() -> Scorer {
    let input = scoring_section::Config {
        tier_models: None,
        complexity_thresholds: None,
        dimension_weights: None,
        tier_boundaries: None,
        reasoning_override_min_score: None,
        code_keywords: Some(vec!["api".to_owned()]),
        reasoning_keywords: None,
        technical_keywords: None,
        custom_technical_keywords: None,
        simple_keywords: Some(Vec::new()),
        default_model: None,
    };
    Scorer::new(scoring_config::Config::resolve(&input).unwrap()).unwrap()
}

// the catalog's priced entries: jev-latest at 42e-9 per input token, jev-large at 1e-7/2e-7, and jev-input-only with no output price
pub(super) fn catalog() -> Arc<ModelCatalog> {
    let mut entries = BTreeMap::new();
    entries.insert(
        "typesafe/jev-latest".to_owned(),
        entry("typesafe/jev-latest", Some("0.000000042"), Some("0")),
    );
    entries.insert(
        "typesafe/jev-large".to_owned(),
        entry("typesafe/jev-large", Some("0.0000001"), Some("0.0000002")),
    );
    entries.insert(
        "typesafe/jev-input-only".to_owned(),
        entry("typesafe/jev-input-only", Some("0.000000042"), None),
    );
    let lookup = entries
        .keys()
        .map(|name| (name.clone(), Arc::<str>::from(name.as_str())))
        .collect();
    Arc::new(ModelCatalog {
        entries,
        lookup,
        generalizations: CatalogGeneralizations::default(),
        warnings: Vec::new(),
        revision: None,
        adopted_size: 0,
    })
}

pub(super) fn entry(name: &str, input: Option<&str>, output: Option<&str>) -> CatalogEntry {
    let mut values = PricingValues {
        cache: CachePricing::default(),
        input: InputPricing::default(),
        output: OutputPricing::default(),
        other: OtherPricing::default(),
    };
    values.input.input_token = input.map(|price| Decimal::from_str(price).unwrap());
    values.output.output_token = output.map(|price| Decimal::from_str(price).unwrap());
    CatalogEntry {
        name: name.to_owned(),
        fields: ModelFields::default(),
        prices: PriceFields {
            values,
            provider_specific: ProviderSpecificPricing::default(),
            guardrail_units: None,
            metadata: MetadataPricing::default(),
            off_peak: None,
            search_context: None,
            tiers: Vec::new(),
        },
    }
}

pub(super) fn clock_fn(clock: Arc<AtomicU64>) -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(move || {
        let millis = clock.load(Ordering::SeqCst);
        f64::from(u32::try_from(millis).unwrap_or(u32::MAX)).mul_add(0.001_f64, 0.0_f64)
    })
}

pub(super) fn service(
    settings: Settings,
    observer: Option<Arc<dyn super::logging::JevResponseObserver>>,
    clock: Arc<AtomicU64>,
    transport: Arc<dyn super::transport::JevTransport>,
) -> JevClassifierService {
    JevClassifierService::new(
        settings,
        JevServiceDeps {
            transport,
            scorer: scorer(),
            catalog: catalog(),
            observer,
            clock: clock_fn(clock),
        },
    )
}

pub(super) fn timeout(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

// the direct endpoint's typed System One answer, encoded the way TypeSafe returns it
pub(super) fn verdict_body(
    choice: &str,
    confidence: f64,
    probabilities: &[(&str, f64)],
    model: Option<&str>,
    usage: Option<(u64, u64)>,
) -> Vec<u8> {
    let answer = JevChoiceAnswer {
        kind: ChoiceType::Choice,
        choice: choice.to_owned(),
        probabilities: probabilities
            .iter()
            .map(|(label, probability)| ((*label).to_owned(), *probability))
            .collect(),
        confidence,
    };
    let response = JevSystemOneResponse {
        model: model.map(str::to_owned),
        answers: IndexMap::from([("tier".to_owned(), answer)]),
        classifier_cost: None,
        classifier_provider: None,
        usage: usage.map(|(input, output)| JevUsage {
            input_tokens: input,
            output_tokens: output,
        }),
    };
    serde_json::to_vec(&response).unwrap()
}

#[rstest]
fn replays_the_jev_verdict_corpus(#[files("fuzz/corpus/jev_verdict/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let outcome = parse_verdict(&bytes);
    if name.contains("-valid") {
        let response = outcome.unwrap();
        assert_eq!(
            response
                .answers
                .get("tier")
                .map(|answer| answer.choice.as_str()),
            Some("SIMPLE"),
            "{name} must decode"
        );
    } else {
        let _error = outcome.unwrap_err();
    }
}

#[tokio::test]
async fn classifier_cost_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::default());
    let reply = || Reply::Http {
        status: 200,
        body: verdict_body(
            "SIMPLE",
            0.9_f64,
            &[("SIMPLE", 0.9_f64)],
            None,
            Some((1_000_000, 0)),
        ),
    };
    let classifier = JevClassifierService::new(
        deciding_http(&["SIMPLE"]),
        JevServiceDeps {
            transport: Arc::new(ScriptedTransport::new(vec![reply(), reply()])),
            scorer: scorer(),
            catalog: Arc::clone(&store),
            observer: None,
            clock: clock_fn(Arc::default()),
        },
    );
    let query = request(PROMPT, None, None);
    let before = classifier.classify(&query).await.unwrap();
    assert_eq!(before.verdict.unwrap().cost, None);
    store.store(Arc::new(CatalogSnapshot::from(catalog())));
    let after = classifier.classify(&query).await.unwrap();
    assert_eq!(after.verdict.unwrap().cost, Some(Decimal::new(42, 3)));
}
