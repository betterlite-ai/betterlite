#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::pending;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::time::sleep;

use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config as scoring_config;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::outcome::Classification;
use crate::llm_classifier::service::ClassifierRequest;
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use super::classify::{DEFAULT_MODEL_SIGNAL, PluginClassifier, default_model_outcome};
use super::error::{PluginCallError, RoutingPluginError};
use super::pipeline::{CANDIDATES_KEY, SIGNALS_KEY, run_routing_plugins};
use super::tier_pick::{TierRequest, pick_with_plugins};
use super::{
    ClassifierPlugin, MAX_PLUGIN_JSON_BYTES, PluginMessages, RoutingContext, RoutingPlugin,
    Verdict, parse_plugin_context,
};

// keeps the listed models, records the candidates it saw, and publishes its own signal
struct Keep {
    models: Vec<&'static str>,
    signal: &'static str,
    seen: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl RoutingPlugin for Keep {
    async fn run(&self, context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        self.seen
            .lock()
            .unwrap()
            .push(context.candidate_models.clone());
        let mut next = context.clone();
        next.candidate_models
            .retain(|model| self.models.contains(&model.as_str()));
        next.signals
            .insert(self.signal.to_owned(), Json::Bool(true));
        Ok(serde_json::to_vec(&next).unwrap())
    }
}

struct Raises;

#[async_trait]
impl RoutingPlugin for Raises {
    async fn run(&self, _context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        Err(PluginCallError::Raised {
            class: "builtins.RuntimeError".to_owned(),
        })
    }
}

enum Answer {
    Now(Result<Verdict, PluginCallError>),
    After(Duration, &'static str),
    Hang,
}

struct Scripted {
    answer: Answer,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ClassifierPlugin for Scripted {
    async fn classify(
        &self,
        context: &RoutingContext,
        _deadline: Duration,
    ) -> Result<Verdict, PluginCallError> {
        self.seen
            .lock()
            .unwrap()
            .clone_from(&context.candidate_models);
        match &self.answer {
            Answer::Now(verdict) => verdict.clone(),
            Answer::After(delay, label) => {
                sleep(*delay).await;
                Ok(Verdict::Tier((*label).to_owned()))
            }
            Answer::Hang => pending().await,
        }
    }
}

fn keep(models: &[&'static str], signal: &'static str) -> Arc<Keep> {
    Arc::new(Keep {
        models: models.to_vec(),
        signal,
        seen: Mutex::new(Vec::new()),
    })
}

fn entry(name: &str) -> TierModelEntry {
    TierModelEntry {
        model_name: name.to_owned(),
        params: IndexMap::new(),
    }
}

fn tiers(fallback: Option<&str>) -> TierSet {
    TierSet {
        definitions: None,
        pools: IndexMap::from([
            ("SIMPLE".to_owned(), TierPool::Single(entry("m-s"))),
            ("MEDIUM".to_owned(), TierPool::Single(entry("m-m"))),
            (
                "COMPLEX".to_owned(),
                TierPool::Pool(vec![entry("m-c1"), entry("m-c2")]),
            ),
            ("REASONING".to_owned(), TierPool::Pool(Vec::new())),
        ]),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: fallback.map(str::to_owned),
    }
}

fn scorer() -> Scorer {
    Scorer::new(scoring_config::Config::resolve(&scoring_section::Config::default()).unwrap())
        .unwrap()
}

fn names(models: &[&str]) -> Vec<String> {
    models.iter().map(|model| (*model).to_owned()).collect()
}

async fn classify(
    answer: Answer,
    fallback: ClassifierFallback,
    fallback_tier: Option<&str>,
) -> (Result<Classification, ClassifierError>, Vec<String>) {
    let plugin = Scripted {
        answer,
        seen: Mutex::new(Vec::new()),
    };
    let (set, local) = (tiers(fallback_tier), scorer());
    let classifier = PluginClassifier {
        plugin: Some(&plugin),
        tiers: &set,
        classifier_fallback: fallback,
        scorer: &local,
        timeout: Duration::from_millis(3000),
        default_model: Some("m-c2"),
    };
    let request = ClassifierRequest {
        prompt: "hello",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    let outcome = classifier
        .classify(&request, PluginMessages::default(), JsonObject::new())
        .await;
    (outcome, plugin.seen.lock().unwrap().clone())
}

fn plugin_signal(tier: ComplexityTier) -> Classification {
    Classification {
        tier: Tier::BuiltIn(tier),
        score: None,
        signals: vec![format!("classifier-plugin:{}", tier.name())],
        cause: RoutingDecisionCause::ClassifierPlugin,
        classifier_cost: None,
    }
}

enum Behavior {
    OrderAndSignals,
    UnnarrowedKeepsPool,
    TierLabel,
    InTimeAnswer,
    DeclineTakesFallbackTier,
    TimeoutTakesDefaultModel,
    FailureTakesScorer,
    DefaultModelOutsidePools,
    TierPick,
}

#[rstest]
#[case::order_and_signals(Behavior::OrderAndSignals)]
#[case::unnarrowed_keeps_pool(Behavior::UnnarrowedKeepsPool)]
#[case::tier_label(Behavior::TierLabel)]
#[case::in_time_answer(Behavior::InTimeAnswer)]
#[case::decline_takes_fallback_tier(Behavior::DeclineTakesFallbackTier)]
#[case::timeout_takes_default_model(Behavior::TimeoutTakesDefaultModel)]
#[case::failure_takes_scorer(Behavior::FailureTakesScorer)]
#[case::default_model_outside_pools(Behavior::DefaultModelOutsidePools)]
#[case::tier_pick(Behavior::TierPick)]
#[tokio::test(start_paused = true)]
async fn routing_plugins_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::OrderAndSignals => {
            let (first, second) = (keep(&["a", "b"], "first"), keep(&["b", "c"], "second"));
            let shared = Arc::clone(&second);
            let plugins: Vec<Arc<dyn RoutingPlugin>> = vec![first, shared];
            let mut metadata = JsonObject::from([("user".to_owned(), Json::Text("u".to_owned()))]);
            let context = run_routing_plugins(
                &plugins,
                names(&["a", "b", "c"]),
                PluginMessages::default(),
                &mut metadata,
            )
            .await
            .unwrap();
            assert_eq!(context.candidate_models, names(&["b"]));
            assert_eq!(
                second.seen.lock().unwrap().clone(),
                vec![names(&["a", "b"])]
            );
            let signals = JsonObject::from([
                ("first".to_owned(), Json::Bool(true)),
                ("second".to_owned(), Json::Bool(true)),
            ]);
            assert_eq!(metadata.get(SIGNALS_KEY), Some(&Json::Object(signals)));
            let kept = Json::List(vec![Json::Text("b".to_owned())]);
            assert_eq!(metadata.get(CANDIDATES_KEY), Some(&kept));
            assert_eq!(metadata.get("user"), Some(&Json::Text("u".to_owned())));
        }
        Behavior::UnnarrowedKeepsPool => {
            let plugins: Vec<Arc<dyn RoutingPlugin>> = vec![keep(&["a", "b"], "all")];
            let mut metadata = JsonObject::new();
            run_routing_plugins(
                &plugins,
                names(&["a", "b"]),
                PluginMessages::default(),
                &mut metadata,
            )
            .await
            .unwrap();
            assert!(metadata.contains_key(SIGNALS_KEY));
            assert_eq!(metadata.get(CANDIDATES_KEY), None);
        }
        Behavior::TierLabel => {
            let answer = Answer::Now(Ok(Verdict::Tier(" complex ".to_owned())));
            let (outcome, seen) = classify(answer, ClassifierFallback::Heuristic, None).await;
            assert_eq!(outcome.unwrap(), plugin_signal(ComplexityTier::Complex));
            assert_eq!(seen, names(&["m-s", "m-m", "m-c1", "m-c2"]));
        }
        Behavior::InTimeAnswer => {
            let answer = Answer::After(Duration::from_millis(2999), "SIMPLE");
            let (outcome, _seen) = classify(answer, ClassifierFallback::Heuristic, None).await;
            assert_eq!(outcome.unwrap(), plugin_signal(ComplexityTier::Simple));
        }
        Behavior::DeclineTakesFallbackTier => {
            let answer = Answer::Now(Ok(Verdict::Declined));
            let (outcome, _seen) =
                classify(answer, ClassifierFallback::Heuristic, Some("MEDIUM")).await;
            let classification = outcome.unwrap();
            assert_eq!(classification.signals, vec!["classifier-fallback:MEDIUM"]);
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::ClassifierFallback
            );
        }
        Behavior::TimeoutTakesDefaultModel => {
            let (outcome, _seen) =
                classify(Answer::Hang, ClassifierFallback::DefaultModel, None).await;
            let classification = outcome.unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(classification.signals, vec![DEFAULT_MODEL_SIGNAL]);
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::DefaultModelFallback
            );
        }
        Behavior::FailureTakesScorer => {
            let raised = PluginCallError::Raised {
                class: "builtins.KeyError".to_owned(),
            };
            let (outcome, _seen) = classify(
                Answer::Now(Err(raised)),
                ClassifierFallback::Heuristic,
                None,
            )
            .await;
            let classification = outcome.unwrap();
            assert!(classification.score.is_some());
            assert_ne!(classification.cause, RoutingDecisionCause::ClassifierPlugin);
        }
        Behavior::DefaultModelOutsidePools => {
            let outside = default_model_outcome(&tiers(None), Some("elsewhere"));
            assert_eq!(outside.tier, Tier::BuiltIn(ComplexityTier::Medium));
            let unset = default_model_outcome(&tiers(None), None);
            assert_eq!(unset.tier, Tier::BuiltIn(ComplexityTier::Medium));
            let simple = default_model_outcome(&tiers(None), Some("m-s"));
            assert_eq!(simple.tier, Tier::BuiltIn(ComplexityTier::Simple));
        }
        Behavior::TierPick => {
            let only = keep(&["m-c2"], "budget");
            let shared = Arc::clone(&only);
            let plugins: Vec<Arc<dyn RoutingPlugin>> = vec![shared];
            let set = tiers(None);
            let request = TierRequest {
                tiers: &set,
                tier_key: "COMPLEX",
                allowed_models: None,
                messages: PluginMessages::default(),
                metadata: JsonObject::new(),
            };
            let picked = pick_with_plugins(&plugins, request, &mut StdRng::seed_from_u64(3)).await;
            assert_eq!(picked.unwrap(), "m-c2");
            assert_eq!(
                only.seen.lock().unwrap().clone(),
                vec![names(&["m-c1", "m-c2"])]
            );
        }
    }
}

enum Boundary {
    ReplyAtLimit,
    ReplyOverLimit,
    ReplyNotContext,
    PluginRaises,
    EmptyTierDenies,
    NoModelsForTier,
    AllowedNarrowsPool,
    Cancelled,
    TimeoutPastDeadline,
    UnknownTier,
    TierWithoutModels,
    NotText,
    NoPlugin,
}

fn padded_reply(size: usize) -> Vec<u8> {
    let mut reply =
        br#"{"raw_messages":[],"structured_messages":[],"candidate_models":["a"]}"#.to_vec();
    reply.resize(size, b' ');
    reply
}

async fn fallback_signals(answer: Answer) -> Vec<String> {
    let (outcome, _seen) = classify(answer, ClassifierFallback::Heuristic, Some("SIMPLE")).await;
    outcome.unwrap().signals
}

fn tier_request<'set>(set: &'set TierSet, allowed: Option<&'set [String]>) -> TierRequest<'set> {
    TierRequest {
        tiers: set,
        tier_key: "COMPLEX",
        allowed_models: allowed,
        messages: PluginMessages::default(),
        metadata: JsonObject::new(),
    }
}

#[rstest]
#[case::reply_at_limit(Boundary::ReplyAtLimit)]
#[case::reply_over_limit(Boundary::ReplyOverLimit)]
#[case::reply_not_context(Boundary::ReplyNotContext)]
#[case::plugin_raises(Boundary::PluginRaises)]
#[case::empty_tier_denies(Boundary::EmptyTierDenies)]
#[case::no_models_for_tier(Boundary::NoModelsForTier)]
#[case::allowed_narrows_pool(Boundary::AllowedNarrowsPool)]
#[case::cancelled(Boundary::Cancelled)]
#[case::timeout_past_deadline(Boundary::TimeoutPastDeadline)]
#[case::unknown_tier(Boundary::UnknownTier)]
#[case::tier_without_models(Boundary::TierWithoutModels)]
#[case::not_text(Boundary::NotText)]
#[case::no_plugin(Boundary::NoPlugin)]
#[tokio::test(start_paused = true)]
async fn routing_plugins_boundaries(#[case] boundary: Boundary) {
    let fallback = vec!["classifier-fallback:SIMPLE".to_owned()];
    let set = tiers(None);
    match boundary {
        Boundary::ReplyAtLimit => {
            let parsed = parse_plugin_context(&padded_reply(MAX_PLUGIN_JSON_BYTES)).unwrap();
            assert_eq!(parsed.candidate_models, names(&["a"]));
        }
        Boundary::ReplyOverLimit => {
            let error = parse_plugin_context(&padded_reply(MAX_PLUGIN_JSON_BYTES + 1)).unwrap_err();
            assert!(
                matches!(error, RoutingPluginError::ReplyTooLarge { size, limit } if size == MAX_PLUGIN_JSON_BYTES + 1 && limit == 0x0010_0000)
            );
        }
        Boundary::ReplyNotContext => {
            let error = parse_plugin_context(br#"{"candidate_models":"a"}"#).unwrap_err();
            assert!(matches!(error, RoutingPluginError::Reply { .. }));
        }
        Boundary::PluginRaises => {
            let plugins: Vec<Arc<dyn RoutingPlugin>> =
                vec![keep(&["a"], "first"), Arc::new(Raises)];
            let mut metadata = JsonObject::new();
            let error = run_routing_plugins(
                &plugins,
                names(&["a"]),
                PluginMessages::default(),
                &mut metadata,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                error,
                RoutingPluginError::Plugin {
                    index: 1,
                    source: PluginCallError::Raised { .. }
                }
            ));
            assert!(metadata.is_empty());
        }
        Boundary::EmptyTierDenies => {
            let plugins: Vec<Arc<dyn RoutingPlugin>> = vec![keep(&[], "deny")];
            let error = pick_with_plugins(
                &plugins,
                tier_request(&set, None),
                &mut StdRng::seed_from_u64(1),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(error, RoutingPluginError::NoCandidatesLeft { tier } if tier == "COMPLEX")
            );
        }
        Boundary::NoModelsForTier => {
            let none: Vec<String> = Vec::new();
            let watcher = keep(&["m-c1"], "never");
            let shared = Arc::clone(&watcher);
            let plugins: Vec<Arc<dyn RoutingPlugin>> = vec![shared];
            let error = pick_with_plugins(
                &plugins,
                tier_request(&set, Some(&none)),
                &mut StdRng::seed_from_u64(1),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(error, RoutingPluginError::NoModelsForTier { tier } if tier == "COMPLEX")
            );
            assert!(watcher.seen.lock().unwrap().is_empty());
        }
        Boundary::AllowedNarrowsPool => {
            let watcher = keep(&["m-c1", "m-c2"], "all");
            let shared = Arc::clone(&watcher);
            let plugins: Vec<Arc<dyn RoutingPlugin>> = vec![shared];
            let allowed = names(&["m-c1"]);
            let picked = pick_with_plugins(
                &plugins,
                tier_request(&set, Some(&allowed)),
                &mut StdRng::seed_from_u64(5),
            )
            .await
            .unwrap();
            assert_eq!(picked, "m-c1");
            assert_eq!(watcher.seen.lock().unwrap().clone(), vec![names(&["m-c1"])]);
        }
        Boundary::Cancelled => {
            let (outcome, _seen) = classify(
                Answer::Now(Err(PluginCallError::Cancelled)),
                ClassifierFallback::Heuristic,
                Some("SIMPLE"),
            )
            .await;
            assert!(matches!(outcome, Err(ClassifierError::Cancelled)));
        }
        Boundary::TimeoutPastDeadline => {
            let late = Answer::After(Duration::from_millis(3001), "COMPLEX");
            assert_eq!(fallback_signals(late).await, fallback);
            let reported = Answer::Now(Err(PluginCallError::TimedOut));
            assert_eq!(fallback_signals(reported).await, fallback);
        }
        Boundary::UnknownTier => {
            let unknown = Answer::Now(Ok(Verdict::Tier("HARDEST".to_owned())));
            assert_eq!(fallback_signals(unknown).await, fallback);
        }
        Boundary::TierWithoutModels => {
            let empty = Answer::Now(Ok(Verdict::Tier("REASONING".to_owned())));
            assert_eq!(fallback_signals(empty).await, fallback);
        }
        Boundary::NotText => {
            let number = Answer::Now(Ok(Verdict::NotText {
                type_name: "int".to_owned(),
            }));
            assert_eq!(fallback_signals(number).await, fallback);
        }
        Boundary::NoPlugin => {
            let (local, fallback_set) = (scorer(), tiers(Some("SIMPLE")));
            let classifier = PluginClassifier {
                plugin: None,
                tiers: &fallback_set,
                classifier_fallback: ClassifierFallback::Heuristic,
                scorer: &local,
                timeout: Duration::from_millis(1),
                default_model: None,
            };
            let request = ClassifierRequest {
                prompt: "hello",
                system_prompt: None,
                request_kwargs: None,
                messages: &[],
                markers: &[],
                encrypted_task: None,
            };
            let outcome = classifier
                .classify(&request, PluginMessages::default(), JsonObject::new())
                .await;
            assert_eq!(outcome.unwrap().signals, fallback);
        }
    }
}

#[rstest]
fn replays_the_plugin_json_corpus(#[files("fuzz/corpus/plugin_json/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    if name.contains("-valid") {
        parse_plugin_context(&bytes).unwrap();
    } else {
        parse_plugin_context(&bytes).unwrap_err();
    }
}
