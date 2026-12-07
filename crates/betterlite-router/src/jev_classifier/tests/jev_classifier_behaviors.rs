#![cfg(test)]

use std::collections::VecDeque;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::TokenCount;
use betterlite_models::decisions::systemone::{DecisionAnswer, DecisionsResponse, DecisionsUsage};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde_json::Number;
use tokio::time::sleep;

use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::llm_classifier::call::{CLASSIFIER_CALL_ORIGIN, INTERNAL_CALL_ORIGIN_KEY};
use crate::llm_classifier::outcome::{CIRCUIT_OPEN_SIGNAL, Classification, ClassifierOutcome};
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::TierPool;

use super::super::logging::{JevLogError, JevLogRecord, JevResponseObserver};
use super::super::service::JevClassifierService;
use super::super::settings::Settings;
use super::super::transport::{JevCall, JevHttpReply, JevReply, JevTransport, JevTransportError};
use super::super::wire::{JevChoiceQuestion, JevSystemOneRequest};
use super::{
    PROMPT, custom_tiers, deployment_config, pool, request, section_config, service, settings,
    tiers, timeout, verdict_body,
};

pub(super) fn classified(classification: &ClassifierOutcome) -> &Classification {
    match classification {
        ClassifierOutcome::Classified(found) => found,
        ClassifierOutcome::DefaultModelFallback { signal } => {
            panic!("expected a classification, got the default-model fallback {signal:?}")
        }
    }
}

pub(super) fn deciding_http(names: &[&str]) -> Settings {
    settings(
        &section_config(),
        &tiers(names),
        ClassifierFallback::Heuristic,
    )
}

fn deciding_deployment(deployment_name: &str) -> Settings {
    settings(
        &deployment_config(deployment_name),
        &tiers(&["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"]),
        ClassifierFallback::Heuristic,
    )
}

pub(super) enum Reply {
    Http { status: u16, body: Vec<u8> },
    Decisions(Box<DecisionsResponse>),
    Crossed,
    Failed,
    Unsupported,
    Timeout,
    Hang,
}

#[derive(Clone)]
enum RecordedCall {
    Http {
        url: String,
        authorization: String,
        body: Vec<u8>,
        timeout: std::time::Duration,
    },
    Decisions {
        model: String,
        state: String,
        questions: IndexMap<String, JevChoiceQuestion>,
        timeout: std::time::Duration,
        metadata: RequestKwargs,
        proxy_server_request: Json,
        turn_off_message_logging: Option<bool>,
        session: RequestKwargs,
    },
}

#[derive(Default)]
pub(super) struct ScriptedTransport {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl ScriptedTransport {
    pub(super) fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn call_count(&self) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn last_call(&self) -> RecordedCall {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
            .expect("the transport was never called")
    }
}

#[async_trait]
impl JevTransport for ScriptedTransport {
    async fn call(&mut self, call: JevCall<'_>) -> Result<JevReply, JevTransportError> {
        match call {
            JevCall::Http(request) => {
                self.calls
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(RecordedCall::Http {
                        url: request.url.clone(),
                        authorization: request.authorization.expose_secret().to_owned(),
                        body: request.body.clone(),
                        timeout: request.timeout,
                    });
            }
            JevCall::Decisions(dispatch) => {
                self.calls
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(RecordedCall::Decisions {
                        model: dispatch.model.clone(),
                        state: dispatch.state.clone(),
                        questions: dispatch.questions.clone(),
                        timeout: dispatch.timeout,
                        metadata: dispatch.metadata.clone(),
                        proxy_server_request: dispatch.proxy_server_request.clone(),
                        turn_off_message_logging: dispatch.turn_off_message_logging,
                        session: dispatch.session.clone(),
                    });
            }
        }
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(Reply::Failed);
        match reply {
            Reply::Http { status, body } => match call {
                JevCall::Http(request) => Ok(JevReply::Http(Box::new(JevHttpReply {
                    status,
                    body,
                    url: request.url.clone(),
                }))),
                JevCall::Decisions(_) => Ok(JevReply::Http(Box::new(JevHttpReply {
                    status,
                    body,
                    url: "unused".to_owned(),
                }))),
            },
            Reply::Decisions(response) => Ok(JevReply::Decisions(response)),
            Reply::Crossed => match call {
                JevCall::Http(_) => Ok(JevReply::Decisions(Box::new(decisions_response("SIMPLE")))),
                JevCall::Decisions(_) => Ok(JevReply::Http(Box::new(JevHttpReply {
                    status: 200,
                    body: verdict_body("SIMPLE", 0.5_f64, &[("SIMPLE", 0.5_f64)], None, None),
                    url: "crossed".to_owned(),
                }))),
            },
            Reply::Failed => Err(JevTransportError::Failed {
                message: "the provider failed".to_owned(),
            }),
            Reply::Unsupported => Err(JevTransportError::Unsupported { kind: "none" }),
            Reply::Timeout => Err(JevTransportError::Timeout),
            Reply::Hang => {
                sleep(std::time::Duration::from_secs(60)).await;
                Ok(JevReply::Http(Box::new(JevHttpReply {
                    status: 200,
                    body: Vec::new(),
                    url: "hang".to_owned(),
                })))
            }
        }
    }
}

#[derive(Default)]
pub(super) struct CapturingObserver {
    records: Mutex<Vec<JevLogRecord>>,
    fail: bool,
}

impl CapturingObserver {
    fn failing() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            fail: true,
        }
    }

    pub(super) fn records(&self) -> Vec<JevLogRecord> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl JevResponseObserver for CapturingObserver {
    fn observe(&self, record: &JevLogRecord) -> Result<(), JevLogError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        if self.fail {
            return Err(JevLogError::Dispatch {
                message: "the sink is down".to_owned(),
            });
        }
        Ok(())
    }
}

fn decisions_response(choice: &str) -> DecisionsResponse {
    let mut probabilities = IndexMap::new();
    probabilities.insert(choice.to_owned(), Number::from_f64(0.9_f64).unwrap());
    let mut answers = IndexMap::new();
    answers.insert(
        "tier".to_owned(),
        DecisionAnswer::Choice {
            choice: choice.to_owned(),
            confidence: Number::from_f64(0.9_f64).unwrap(),
            probabilities,
            extra: IndexMap::new(),
        },
    );
    DecisionsResponse {
        model: Some("jev-latest".to_owned()),
        answers,
        usage: None,
        hidden_params: IndexMap::new(),
        extra: IndexMap::new(),
    }
}

fn with_usage(mut response: DecisionsResponse) -> DecisionsResponse {
    response.usage = Some(DecisionsUsage {
        input_tokens: TokenCount(Number::from(1_000_000_u64)),
        output_tokens: TokenCount(Number::from(2_000_000_u64)),
        cached_tokens: TokenCount::default(),
        cache_write_tokens: TokenCount::default(),
        extra: IndexMap::new(),
    });
    response
}

fn attribution_kwargs() -> RequestKwargs {
    let mut metadata = IndexMap::new();
    metadata.insert(
        "user_api_key".to_owned(),
        Json::Text("sk-caller-key".to_owned()),
    );
    let mut body = IndexMap::new();
    body.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
    body.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    let mut proxy = IndexMap::new();
    proxy.insert("body".to_owned(), Json::Object(body));
    let mut kwargs = IndexMap::new();
    kwargs.insert("metadata".to_owned(), Json::Object(metadata));
    kwargs.insert("proxy_server_request".to_owned(), Json::Object(proxy));
    kwargs.insert(
        "litellm_session_id".to_owned(),
        Json::Text("session-7".to_owned()),
    );
    kwargs.insert(
        "litellm_trace_id".to_owned(),
        Json::Text("trace-9".to_owned()),
    );
    kwargs.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    kwargs.insert("user".to_owned(), Json::Text("caller".to_owned()));
    kwargs
}

fn object(value: &Json) -> &IndexMap<String, Json> {
    match value {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("expected a JSON object, got {value:?}")
        }
    }
}

#[derive(Clone, Copy)]
enum Behavior {
    HttpVerdictAttribution,
    DeploymentVerdict,
    DeploymentCostFromHiddenParams,
    ResponseModelPricesTheCall,
    LoggingRecordDispatched,
    ObserverFailureKeepsVerdict,
    ProviderFailureFallsBackToScorer,
    TimeoutOpensCircuit,
    ProviderFailureKeepsCircuitClosed,
    FallbackTierWins,
    DefaultModelFallbackKeepsCircuitSignal,
    EncryptedTaskSkipsTheCall,
    UnknownTierFallsBack,
    TierWithoutModelsFallsBack,
    MalformedVerdictFallsBack,
    NonSuccessStatusFallsBack,
    WrongReplyKindFallsBack,
    CustomTierCriteriaAndSelection,
    DispatchArgumentsCarryAttribution,
    HttpTimeoutErrorFallsBack,
    UnsupportedTransportFallsBack,
}

#[rstest]
#[case::http_verdict_attribution(Behavior::HttpVerdictAttribution)]
#[case::deployment_verdict(Behavior::DeploymentVerdict)]
#[case::deployment_cost_from_hidden_params(Behavior::DeploymentCostFromHiddenParams)]
#[case::response_model_prices_the_call(Behavior::ResponseModelPricesTheCall)]
#[case::logging_record_dispatched(Behavior::LoggingRecordDispatched)]
#[case::observer_failure_keeps_verdict(Behavior::ObserverFailureKeepsVerdict)]
#[case::provider_failure_falls_back_to_scorer(Behavior::ProviderFailureFallsBackToScorer)]
#[case::timeout_opens_circuit(Behavior::TimeoutOpensCircuit)]
#[case::provider_failure_keeps_circuit_closed(Behavior::ProviderFailureKeepsCircuitClosed)]
#[case::fallback_tier_wins(Behavior::FallbackTierWins)]
#[case::default_model_fallback_keeps_circuit_signal(
    Behavior::DefaultModelFallbackKeepsCircuitSignal
)]
#[case::encrypted_task_skips_the_call(Behavior::EncryptedTaskSkipsTheCall)]
#[case::unknown_tier_falls_back(Behavior::UnknownTierFallsBack)]
#[case::tier_without_models_falls_back(Behavior::TierWithoutModelsFallsBack)]
#[case::malformed_verdict_falls_back(Behavior::MalformedVerdictFallsBack)]
#[case::non_success_status_falls_back(Behavior::NonSuccessStatusFallsBack)]
#[case::wrong_reply_kind_falls_back(Behavior::WrongReplyKindFallsBack)]
#[case::custom_tier_criteria_and_selection(Behavior::CustomTierCriteriaAndSelection)]
#[case::dispatch_arguments_carry_attribution(Behavior::DispatchArgumentsCarryAttribution)]
#[case::http_timeout_error_falls_back(Behavior::HttpTimeoutErrorFallsBack)]
#[case::unsupported_transport_falls_back(Behavior::UnsupportedTransportFallsBack)]
#[tokio::test]
async fn jev_classifier_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::HttpVerdictAttribution => {
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"]),
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body(
                        "SIMPLE",
                        0.75_f64,
                        &[("SIMPLE", 0.75_f64), ("MEDIUM", 0.25_f64)],
                        None,
                        Some((1_000_000, 2_000_000)),
                    ),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let classification = classified(&outcome.outcome);
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
            assert_eq!(classification.score, None);
            assert_eq!(
                classification.signals,
                vec![
                    "jev-classifier:SIMPLE".to_owned(),
                    "jev-confidence=0.750000".to_owned(),
                    "tier-probability:SIMPLE=0.750000".to_owned(),
                    "tier-probability:MEDIUM=0.250000".to_owned(),
                ]
            );
            assert_eq!(classification.cause, RoutingDecisionCause::JevClassifier);
            assert_eq!(
                classification.classifier_cost,
                Some(Decimal::from_str("0.042").unwrap())
            );
            assert_eq!(
                outcome.outcome.classifier_cost(),
                classification.classifier_cost
            );
            let verdict = outcome.verdict.expect("a successful verdict");
            assert_eq!(verdict.label, "SIMPLE");
            assert_eq!(verdict.model, "jev-latest");
            assert_eq!(verdict.provider, "typesafe");
            assert!((verdict.confidence - 0.75_f64).abs() < f64::EPSILON);
            assert_eq!(verdict.cost, classification.classifier_cost);
            let call = transport.last_call();
            let RecordedCall::Http {
                url,
                authorization,
                body,
                timeout,
            } = call
            else {
                panic!("the direct branch sends an HTTP call");
            };
            assert_eq!(url, "https://typesafe.test/v1/systemone");
            assert_eq!(authorization, "Bearer sk-config");
            assert_eq!(timeout, super::timeout(3000));
            let request_body: JevSystemOneRequest = serde_json::from_slice(&body).unwrap();
            assert_eq!(request_body.model, "jev-latest");
            assert!(request_body.state.contains("api"));
            let question = request_body.questions.get("tier").unwrap();
            assert_eq!(question.instructions, "Pick the cheapest tier.");
            assert_eq!(question.criteria.len(), 4);
            assert_eq!(
                question.criteria.get("SIMPLE").map(String::as_str),
                Some("Greetings, chitchat, or short factual lookups with known answers")
            );
            assert_eq!(
                question.criteria.get("REASONING").map(String::as_str),
                Some("Open-ended analysis, proofs, tradeoffs, or tasks requiring careful thought")
            );
        }
        Behavior::DeploymentVerdict => {
            let (service, mut transport, _clock) = harness(
                deciding_deployment("typesafe/jev-latest"),
                None,
                vec![Reply::Decisions(Box::new(decisions_response("COMPLEX")))],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let classification = classified(&outcome.outcome);
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(classification.cause, RoutingDecisionCause::JevClassifier);
            assert_eq!(classification.classifier_cost, None);
            assert_eq!(
                classification.signals,
                vec![
                    "jev-classifier:COMPLEX".to_owned(),
                    "jev-confidence=0.900000".to_owned(),
                    "tier-probability:COMPLEX=0.900000".to_owned(),
                ]
            );
            let verdict = outcome.verdict.expect("a successful verdict");
            assert_eq!(verdict.model, "jev-latest");
            let call = transport.last_call();
            let RecordedCall::Decisions {
                model,
                questions,
                timeout,
                proxy_server_request,
                ..
            } = call
            else {
                panic!("the deployment branch sends a Decisions call");
            };
            assert_eq!(model, "typesafe/jev-latest");
            assert_eq!(timeout, super::timeout(3000));
            assert_eq!(questions.len(), 1);
            let proxy = object(&proxy_server_request);
            let body = object(proxy.get("body").expect("the call body"));
            assert_eq!(
                body.get("model"),
                Some(&Json::Text("typesafe/jev-latest".to_owned()))
            );
        }
        Behavior::DeploymentCostFromHiddenParams => {
            let mut response = with_usage(decisions_response("SIMPLE"));
            response.hidden_params.insert(
                "response_cost".to_owned(),
                Json::Number(Number::from_f64(0.25_f64).unwrap()),
            );
            response.hidden_params.insert(
                "custom_llm_provider".to_owned(),
                Json::Text("typesafe".to_owned()),
            );
            let (service, mut transport, _clock) = harness(
                deciding_deployment("typesafe/jev-latest"),
                None,
                vec![Reply::Decisions(Box::new(response))],
            );
            let classification = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let found = classified(&classification.outcome);
            assert_eq!(
                found.classifier_cost,
                Some(Decimal::from_str("0.25").unwrap())
            );
            assert_eq!(
                classification.outcome.classifier_cost(),
                Some(Decimal::from_str("0.25").unwrap())
            );
        }
        Behavior::ResponseModelPricesTheCall => {
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body(
                        "SIMPLE",
                        0.9_f64,
                        &[("SIMPLE", 0.9_f64)],
                        Some("jev-large"),
                        Some((1_000_000, 1_000_000)),
                    ),
                }],
            );
            let classification = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&classification.outcome).classifier_cost,
                Some(Decimal::from_str("0.3").unwrap())
            );
            assert_eq!(
                classification.verdict.and_then(|verdict| verdict.cost),
                Some(Decimal::from_str("0.3").unwrap())
            );
        }
        Behavior::LoggingRecordDispatched => {
            let observer = Arc::new(CapturingObserver::default());
            let kwargs = attribution_kwargs();
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                Some(Arc::<CapturingObserver>::clone(&observer)),
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body("SIMPLE", 0.5_f64, &[("SIMPLE", 0.5_f64)], None, None),
                }],
            );
            let classification = service
                .classify(&request(PROMPT, Some(&kwargs), None), &mut transport)
                .await
                .unwrap();
            assert!(classification.verdict.is_some());
            let records = observer.records();
            assert_eq!(records.len(), 1);
            let record = &records[0];
            assert_eq!(record.model, "typesafe/jev-latest");
            assert!(!record.message_content.is_empty());
            assert_eq!(record.call_type, "pass_through_endpoint");
            assert_eq!(record.function_id, "jev_classifier");
            assert_eq!(record.trace_id.as_deref(), Some("trace-9"));
            assert_eq!(record.session_id.as_deref(), Some("session-7"));
            assert_eq!(record.turn_off_message_logging, Some(true));
            assert_eq!(
                record.metadata.get(INTERNAL_CALL_ORIGIN_KEY),
                Some(&Json::Text(CLASSIFIER_CALL_ORIGIN.to_owned()))
            );
            assert_eq!(record.user.as_deref(), Some("caller"));
            assert_eq!(record.request_body_model, "jev-latest");
            assert_eq!(record.url_route, "https://typesafe.test/v1/systemone");
            assert_eq!(record.custom_llm_provider, "typesafe");
            assert_eq!(record.response_model, None);
            assert_eq!(record.status, 200);
            assert!(record.finished_at >= record.started_at);
        }
        Behavior::ObserverFailureKeepsVerdict => {
            let observer = Arc::new(CapturingObserver::failing());
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                Some(observer),
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body("SIMPLE", 0.5_f64, &[("SIMPLE", 0.5_f64)], None, None),
                }],
            );
            let classification = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&classification.outcome).tier,
                Tier::BuiltIn(ComplexityTier::Simple)
            );
        }
        Behavior::ProviderFailureFallsBackToScorer => {
            let (service, mut transport, _clock) =
                harness(deciding_http(&["SIMPLE"]), None, vec![Reply::Failed]);
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let classification = classified(&outcome.outcome);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert!(classification.score.is_some());
            assert_eq!(outcome.verdict, None);
        }
        Behavior::TimeoutOpensCircuit => {
            let mut configured = deciding_http(&["SIMPLE"]);
            configured.timeout = timeout(5);
            let (service, mut transport, _clock) = harness(
                configured,
                None,
                vec![
                    Reply::Hang,
                    Reply::Http {
                        status: 200,
                        body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
                    },
                ],
            );
            let first = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&first.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            let second = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let classification = classified(&second.outcome);
            assert_eq!(
                classification.signals.last().map(String::as_str),
                Some(CIRCUIT_OPEN_SIGNAL)
            );
            assert_eq!(transport.call_count(), 1);
        }
        Behavior::ProviderFailureKeepsCircuitClosed => {
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                None,
                vec![
                    Reply::Failed,
                    Reply::Http {
                        status: 200,
                        body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
                    },
                ],
            );
            let first = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&first.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            let second = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&second.outcome).tier,
                Tier::BuiltIn(ComplexityTier::Simple)
            );
            assert_eq!(transport.call_count(), 2);
        }
        Behavior::FallbackTierWins => {
            let mut tier_set = tiers(&["SIMPLE", "COMPLEX"]);
            tier_set.fallback = Some("COMPLEX".to_owned());
            let configured = settings(&section_config(), &tier_set, ClassifierFallback::Heuristic);
            let (service, mut transport, _clock) = harness(configured, None, vec![Reply::Failed]);
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let classification = classified(&outcome.outcome);
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::ClassifierFallback
            );
            assert_eq!(
                classification.signals,
                vec!["classifier-fallback:COMPLEX".to_owned()]
            );
            assert_eq!(classification.score, None);
            assert_eq!(outcome.verdict, None);
        }
        Behavior::DefaultModelFallbackKeepsCircuitSignal => {
            let mut configured = settings(
                &section_config(),
                &tiers(&["SIMPLE"]),
                ClassifierFallback::DefaultModel,
            );
            configured.timeout = timeout(5);
            let (service, mut transport, _clock) = harness(configured, None, vec![Reply::Hang]);
            let first = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                first.outcome,
                ClassifierOutcome::DefaultModelFallback { signal: None }
            );
            let second = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                second.outcome,
                ClassifierOutcome::DefaultModelFallback {
                    signal: Some(CIRCUIT_OPEN_SIGNAL.to_owned())
                }
            );
        }
        Behavior::EncryptedTaskSkipsTheCall => {
            let encrypted = Json::Text("ciphertext".to_owned());
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, Some(&encrypted)), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(transport.call_count(), 0);
        }
        Behavior::UnknownTierFallsBack => {
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body("MOON", 0.9_f64, &[("MOON", 0.9_f64)], None, None),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(outcome.verdict, None);
            assert_eq!(
                classified(&outcome.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
        }
        Behavior::TierWithoutModelsFallsBack => {
            let mut configured = deciding_http(&["SIMPLE"]);
            let mut empty = configured.tier_set.clone();
            empty
                .pools
                .insert("REASONING".to_owned(), TierPool::Pool(Vec::new()));
            configured.tier_set = empty;
            let (service, mut transport, _clock) = harness(
                configured,
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body("REASONING", 0.9_f64, &[("REASONING", 0.9_f64)], None, None),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(outcome.verdict, None);
            let mut with_model = deciding_http(&["SIMPLE"]);
            with_model
                .tier_set
                .pools
                .insert("REASONING".to_owned(), pool());
            let (routed, mut second_transport, _clock) = harness(
                with_model,
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body("REASONING", 0.9_f64, &[("REASONING", 0.9_f64)], None, None),
                }],
            );
            let routed_outcome = routed
                .classify(&request(PROMPT, None, None), &mut second_transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&routed_outcome.outcome).tier,
                Tier::BuiltIn(ComplexityTier::Reasoning)
            );
        }
        Behavior::MalformedVerdictFallsBack => {
            let observer = Arc::new(CapturingObserver::default());
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                Some(Arc::<CapturingObserver>::clone(&observer)),
                vec![Reply::Http {
                    status: 200,
                    body: b"{not json".to_vec(),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(outcome.verdict, None);
            assert_eq!(
                classified(&outcome.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert!(observer.records().is_empty());
        }
        Behavior::NonSuccessStatusFallsBack => {
            let (service, mut transport, _clock) = harness(
                deciding_http(&["SIMPLE"]),
                None,
                vec![Reply::Http {
                    status: 500,
                    body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(outcome.verdict, None);
            assert_eq!(
                classified(&outcome.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
        }
        Behavior::WrongReplyKindFallsBack => {
            let (service, mut transport, _clock) =
                harness(deciding_http(&["SIMPLE"]), None, vec![Reply::Crossed]);
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(outcome.verdict, None);
            let (deployed, mut deployed_transport, _clock) = harness(
                deciding_deployment("typesafe/jev-latest"),
                None,
                vec![Reply::Crossed],
            );
            let deployed_outcome = deployed
                .classify(&request(PROMPT, None, None), &mut deployed_transport)
                .await
                .unwrap();
            assert_eq!(deployed_outcome.verdict, None);
        }
        Behavior::CustomTierCriteriaAndSelection => {
            let tier_set = custom_tiers(&[
                ("budget", Some("Cheap requests only")),
                ("premium", None),
                ("SIMPLE", None),
            ]);
            let configured = settings(&section_config(), &tier_set, ClassifierFallback::Heuristic);
            let (service, mut transport, _clock) = harness(
                configured,
                None,
                vec![Reply::Http {
                    status: 200,
                    body: verdict_body(
                        "premium",
                        0.8_f64,
                        &[("budget", 0.2_f64), ("premium", 0.8_f64)],
                        None,
                        None,
                    ),
                }],
            );
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            let classification = classified(&outcome.outcome);
            assert_eq!(classification.tier, Tier::Named("premium".to_owned()));
            assert_eq!(
                classification.signals.first().map(String::as_str),
                Some("jev-classifier:premium")
            );
            let call = transport.last_call();
            let RecordedCall::Http { body, .. } = call else {
                panic!("the direct branch sends an HTTP call");
            };
            let request_body: JevSystemOneRequest = serde_json::from_slice(&body).unwrap();
            let criteria = &request_body.questions.get("tier").unwrap().criteria;
            assert_eq!(
                criteria.get("budget").map(String::as_str),
                Some("Cheap requests only")
            );
            assert_eq!(criteria.get("premium").map(String::as_str), Some("premium"));
            assert_eq!(
                criteria.get("SIMPLE").map(String::as_str),
                Some("Greetings, chitchat, or short factual lookups with known answers")
            );
        }
        Behavior::DispatchArgumentsCarryAttribution => {
            let kwargs = attribution_kwargs();
            let (service, mut transport, _clock) = harness(
                deciding_deployment("typesafe/jev-latest"),
                None,
                vec![Reply::Decisions(Box::new(decisions_response("SIMPLE")))],
            );
            let _outcome = service
                .classify(&request(PROMPT, Some(&kwargs), None), &mut transport)
                .await
                .unwrap();
            let call = transport.last_call();
            let RecordedCall::Decisions {
                state,
                metadata,
                proxy_server_request,
                turn_off_message_logging,
                session,
                ..
            } = call
            else {
                panic!("the deployment branch sends a Decisions call");
            };
            assert!(state.contains("api"));
            assert_eq!(
                metadata.get(INTERNAL_CALL_ORIGIN_KEY),
                Some(&Json::Text(CLASSIFIER_CALL_ORIGIN.to_owned()))
            );
            let proxy = object(&proxy_server_request);
            let masked = object(
                proxy
                    .get("originating_request_masked")
                    .expect("a masked request"),
            );
            assert_eq!(
                masked.get("api_key"),
                Some(&Json::Text("REDACTED".to_owned()))
            );
            assert_eq!(turn_off_message_logging, Some(true));
            assert_eq!(
                session.get("litellm_session_id"),
                Some(&Json::Text("session-7".to_owned()))
            );
            assert_eq!(
                session.get("litellm_trace_id"),
                Some(&Json::Text("trace-9".to_owned()))
            );
        }
        Behavior::HttpTimeoutErrorFallsBack => {
            let mut configured = deciding_http(&["SIMPLE"]);
            configured.circuit_cooldown_seconds = None;
            let (service, mut transport, _clock) = harness(configured, None, vec![Reply::Timeout]);
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(transport.call_count(), 1);
        }
        Behavior::UnsupportedTransportFallsBack => {
            let (service, mut transport, _clock) =
                harness(deciding_http(&["SIMPLE"]), None, vec![Reply::Unsupported]);
            let outcome = service
                .classify(&request(PROMPT, None, None), &mut transport)
                .await
                .unwrap();
            assert_eq!(outcome.verdict, None);
            assert_eq!(
                classified(&outcome.outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
        }
    }
}

pub(super) fn harness(
    configured: Settings,
    observer: Option<Arc<dyn JevResponseObserver>>,
    replies: Vec<Reply>,
) -> (JevClassifierService, ScriptedTransport, Arc<AtomicU64>) {
    let clock = Arc::new(AtomicU64::new(0));
    let classifier = service(configured, observer, Arc::clone(&clock));
    (classifier, ScriptedTransport::new(replies), clock)
}
