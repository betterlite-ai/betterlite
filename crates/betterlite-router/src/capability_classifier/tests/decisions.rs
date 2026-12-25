#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use crate::capability_classifier::decision::{
    DecisionError, Forecasts, JevForecast, LlmV2Forecast, redact_prompt_text,
    with_classifier_forecast,
};
use crate::capability_forecast::forecast::Forecast;
use crate::capability_forecast::verdict::{Boundary, Rule, Verdict};
use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::decision::RoutingDecision;

#[derive(Clone, Copy)]
enum DecisionCase {
    HeuristicForecastWinsPrecedence,
    JevForecastAddsProbabilities,
    LlmV2ForecastAddsRawAndCalibrated,
    LlmV2WithoutCalibration,
    CapabilityForecastAddsVerdict,
    CapabilityWithoutCalibration,
    NonFiniteForecastRejected,
    NoForecastLeavesTheDecision,
    RedactionDropsPromptFields,
    RedactionOffKeepsTheDecision,
    HeaderEnablesRedaction,
}

#[rstest]
#[case::heuristic_forecast_wins_precedence(DecisionCase::HeuristicForecastWinsPrecedence)]
#[case::jev_forecast_adds_probabilities(DecisionCase::JevForecastAddsProbabilities)]
#[case::llm_v2_forecast_adds_raw_and_calibrated(DecisionCase::LlmV2ForecastAddsRawAndCalibrated)]
#[case::llm_v2_without_calibration(DecisionCase::LlmV2WithoutCalibration)]
#[case::capability_forecast_adds_verdict(DecisionCase::CapabilityForecastAddsVerdict)]
#[case::capability_without_calibration(DecisionCase::CapabilityWithoutCalibration)]
#[case::non_finite_forecast_rejected(DecisionCase::NonFiniteForecastRejected)]
#[case::no_forecast_leaves_the_decision(DecisionCase::NoForecastLeavesTheDecision)]
#[case::redaction_drops_prompt_fields(DecisionCase::RedactionDropsPromptFields)]
#[case::redaction_off_keeps_the_decision(DecisionCase::RedactionOffKeepsTheDecision)]
#[case::header_enables_redaction(DecisionCase::HeaderEnablesRedaction)]
fn capability_classifier_decisions(#[case] case: DecisionCase) {
    match case {
        DecisionCase::HeuristicForecastWinsPrecedence => {
            let heuristic = Json::Object(IndexMap::from([(
                "efficient_p_solve".to_owned(),
                number(0.7_f64),
            )]));
            let forecasts = Forecasts {
                heuristic_v2_forecast: Some(heuristic.clone()),
                jev_verdict: Some(jev()),
                llm_v2_forecast: Some(llm_v2(None)),
                capability_forecast: Some(capability_forecast(None)),
            };
            let enriched = with_classifier_forecast(base_decision(), &forecasts).unwrap();
            assert_eq!(enriched.get("heuristic_v2_forecast"), Some(&heuristic));
            assert_eq!(enriched.get("cause"), Some(&cause()));
            assert!(!enriched.contains_key("classifier_probabilities"));
            assert!(!enriched.contains_key("classifier_prompt_version"));
            assert!(!enriched.contains_key("classifier_crux"));
        }
        DecisionCase::JevForecastAddsProbabilities => {
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: Some(jev()),
                llm_v2_forecast: None,
                capability_forecast: Some(capability_forecast(None)),
            };
            let enriched = with_classifier_forecast(base_decision(), &forecasts).unwrap();
            let Some(Json::Object(probabilities)) = enriched.get("classifier_probabilities") else {
                panic!("the jev verdict must add its per-tier probabilities");
            };
            assert_eq!(probabilities.get("SIMPLE"), Some(&number(0.7_f64)));
            assert_eq!(probabilities.get("COMPLEX"), Some(&number(0.3_f64)));
            assert_eq!(
                enriched.get("classifier_confidence"),
                Some(&number(0.9_f64))
            );
            assert!(!enriched.contains_key("classifier_crux"));
        }
        DecisionCase::LlmV2ForecastAddsRawAndCalibrated => {
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: None,
                llm_v2_forecast: Some(llm_v2(Some("cal-v1"))),
                capability_forecast: Some(capability_forecast(None)),
            };
            let enriched = with_classifier_forecast(base_decision(), &forecasts).unwrap();
            assert_eq!(
                enriched.get("classifier_efficient_p_solve"),
                Some(&number(0.8_f64))
            );
            assert_eq!(
                enriched.get("classifier_capable_p_solve"),
                Some(&number(0.3_f64))
            );
            assert_eq!(
                enriched.get("classifier_max_quality_gap"),
                Some(&number(0.5_f64))
            );
            assert_eq!(
                enriched.get("classifier_prompt_version"),
                Some(&Json::Text("llm-v2-1".to_owned()))
            );
            assert_eq!(
                enriched.get("classifier_calibrated_efficient_p_solve"),
                Some(&number(0.82_f64))
            );
            assert_eq!(
                enriched.get("classifier_calibrated_capable_p_solve"),
                Some(&number(0.28_f64))
            );
            assert_eq!(
                enriched.get("classifier_calibration_version"),
                Some(&Json::Text("cal-v1".to_owned()))
            );
            assert!(!enriched.contains_key("classifier_crux"));
        }
        DecisionCase::LlmV2WithoutCalibration => {
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: None,
                llm_v2_forecast: Some(llm_v2(None)),
                capability_forecast: None,
            };
            let enriched = with_classifier_forecast(base_decision(), &forecasts).unwrap();
            assert_eq!(
                enriched.get("classifier_efficient_p_solve"),
                Some(&number(0.8_f64))
            );
            assert!(!enriched.contains_key("classifier_calibrated_efficient_p_solve"));
            assert!(!enriched.contains_key("classifier_calibration_version"));
        }
        DecisionCase::CapabilityForecastAddsVerdict => {
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: None,
                llm_v2_forecast: None,
                capability_forecast: Some(capability_forecast(Some("cap-v1"))),
            };
            let enriched = with_classifier_forecast(base_decision(), &forecasts).unwrap();
            assert_eq!(
                enriched.get("classifier_crux"),
                Some(&Json::Text("quote the ticket text".to_owned()))
            );
            assert_eq!(
                enriched.get("classifier_primary_rule"),
                Some(&Json::Text("SUP-1".to_owned()))
            );
            assert_eq!(
                enriched.get("classifier_capability_boundary"),
                Some(&Json::Text("supported".to_owned()))
            );
            assert_eq!(enriched.get("classifier_p_solve"), Some(&number(0.9_f64)));
            assert_eq!(enriched.get("classifier_threshold"), Some(&number(0.5_f64)));
            assert_eq!(
                enriched.get("classifier_calibrated_p_solve"),
                Some(&number(0.85_f64))
            );
            assert_eq!(
                enriched.get("classifier_calibration_version"),
                Some(&Json::Text("cap-v1".to_owned()))
            );
        }
        DecisionCase::CapabilityWithoutCalibration => {
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: None,
                llm_v2_forecast: None,
                capability_forecast: Some(capability_forecast(None)),
            };
            let enriched = with_classifier_forecast(base_decision(), &forecasts).unwrap();
            assert_eq!(enriched.get("classifier_p_solve"), Some(&number(0.9_f64)));
            assert_eq!(enriched.get("classifier_threshold"), Some(&number(0.5_f64)));
            assert!(!enriched.contains_key("classifier_calibrated_p_solve"));
            assert!(!enriched.contains_key("classifier_calibration_version"));
        }
        DecisionCase::NonFiniteForecastRejected => {
            let mut forecast = capability_forecast(None);
            forecast.verdict.p_solve = f64::NAN;
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: None,
                llm_v2_forecast: None,
                capability_forecast: Some(forecast),
            };
            let error = with_classifier_forecast(base_decision(), &forecasts).unwrap_err();
            assert!(matches!(
                error,
                DecisionError::NonFinite {
                    field: "classifier_p_solve"
                }
            ));
        }
        DecisionCase::NoForecastLeavesTheDecision => {
            let decision = base_decision();
            let unchanged =
                with_classifier_forecast(decision.clone(), &Forecasts::default()).unwrap();
            assert_eq!(unchanged, decision);
        }
        DecisionCase::RedactionDropsPromptFields => {
            let redacted =
                redact_prompt_text(prompt_decision(), Some(&dynamic_kwargs(true)), false);
            for field in [
                "signals",
                "matched_keyword",
                "escalation_keyword",
                "classifier_crux",
            ] {
                assert!(!redacted.contains_key(field), "{field} quotes the prompt");
            }
            assert_eq!(redacted.get("cause"), Some(&cause()));
            assert_eq!(redacted.get("tier"), Some(&tier()));
            assert_eq!(redacted.get("classifier_p_solve"), Some(&number(0.8_f64)));
        }
        DecisionCase::RedactionOffKeepsTheDecision => {
            let decision = prompt_decision();
            let dynamic_off =
                redact_prompt_text(decision.clone(), Some(&dynamic_kwargs(false)), true);
            assert_eq!(dynamic_off, decision);
            let no_request = redact_prompt_text(decision.clone(), None, false);
            assert_eq!(no_request, decision);
        }
        DecisionCase::HeaderEnablesRedaction => {
            let redacted = redact_prompt_text(prompt_decision(), Some(&header_kwargs()), false);
            assert!(!redacted.contains_key("signals"));
            assert!(!redacted.contains_key("classifier_crux"));
            assert_eq!(redacted.get("tier"), Some(&tier()));
        }
    }
}

fn base_decision() -> RoutingDecision {
    let mut decision = RoutingDecision::new();
    decision.insert("cause".to_owned(), cause());
    decision.insert("tier".to_owned(), tier());
    decision
}

fn prompt_decision() -> RoutingDecision {
    let mut decision = base_decision();
    decision.insert("signals".to_owned(), Json::List(Vec::new()));
    decision.insert(
        "matched_keyword".to_owned(),
        Json::Text("ticket".to_owned()),
    );
    decision.insert(
        "escalation_keyword".to_owned(),
        Json::Text("escalate".to_owned()),
    );
    decision.insert(
        "classifier_crux".to_owned(),
        Json::Text("quote the ticket text".to_owned()),
    );
    decision.insert("classifier_p_solve".to_owned(), number(0.8_f64));
    decision
}

fn cause() -> Json {
    Json::Text("capability_classifier".to_owned())
}

fn tier() -> Json {
    Json::Text("SIMPLE".to_owned())
}

fn jev() -> JevForecast {
    JevForecast {
        probabilities: BTreeMap::from([
            ("SIMPLE".to_owned(), 0.7_f64),
            ("COMPLEX".to_owned(), 0.3_f64),
        ]),
        confidence: 0.9_f64,
    }
}

fn llm_v2(calibration: Option<&str>) -> LlmV2Forecast {
    LlmV2Forecast {
        efficient_p_solve: 0.8_f64,
        capable_p_solve: 0.3_f64,
        max_quality_gap: 0.5_f64,
        efficient: 0.82_f64,
        capable: 0.28_f64,
        calibration_version: calibration.map(str::to_owned),
    }
}

fn capability_forecast(calibration: Option<&str>) -> Forecast {
    Forecast {
        verdict: Verdict {
            crux: "quote the ticket text".to_owned(),
            primary_rule: Rule::Sup1,
            capability_boundary: Boundary::Supported,
            p_solve: 0.9_f64,
        },
        threshold: 0.5_f64,
        p_solve: 0.85_f64,
        calibration_version: calibration.map(str::to_owned),
    }
}

fn dynamic_kwargs(flag: bool) -> RequestKwargs {
    let dynamic = IndexMap::from([("turn_off_message_logging".to_owned(), Json::Bool(flag))]);
    RequestKwargs::from([(
        "standard_callback_dynamic_params".to_owned(),
        Json::Object(dynamic),
    )])
}

fn header_kwargs() -> RequestKwargs {
    let headers = IndexMap::from([(
        "litellm-enable-message-redaction".to_owned(),
        Json::Bool(true),
    )]);
    let metadata = IndexMap::from([("headers".to_owned(), Json::Object(headers))]);
    RequestKwargs::from([("metadata".to_owned(), Json::Object(metadata))])
}

fn number(value: f64) -> Json {
    Json::Number(Number::from_f64(value).expect("a finite number"))
}
