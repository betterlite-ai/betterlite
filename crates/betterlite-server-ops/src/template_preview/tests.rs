#![cfg(test)]

mod classes;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_guardrails::content_filter_inputs::images::{
    ImageDescriptionCompletion as _, ImageDescriptionRequest,
};
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_policy::template_catalog::TemplateRecord;
use rstest::rstest;
use std::borrow::Cow;
use std::future::ready;
use std::sync::Arc;
use tower::ServiceExt as _;

use super::error::RunFailure;
use super::filter::TextOnly;
use super::overall::{Action, overall_action};
use super::request::decode_template_test;
use super::route::routes;
use super::run::{
    ContentFilterParams, ContentFilterRunner, GuardrailTestResultEntry, TemplatePreview,
};

fn fixture(input: &str) -> TemplateRecord {
    serde_json::from_str(input).unwrap()
}

struct Fake;

impl ContentFilterRunner for Fake {
    fn run(
        &self,
        params: &ContentFilterParams,
        text: &str,
    ) -> impl Future<Output = Result<Vec<String>, RunFailure>> + Send {
        assert_eq!(text, "original");
        ready(match params.guardrail_name.as_str() {
            "mask" => {
                assert_eq!(params.patterns, Some(fixture(r#"[{"name":"email"}]"#)));
                assert_eq!(params.blocked_words, Some(fixture(r#"["a"]"#)));
                assert_eq!(params.categories, Some(fixture(r#"{"any":1}"#)));
                assert_eq!(params.pattern_redaction_format.as_deref(), Some("<hidden>"));
                assert!(params.default_on);
                Ok(vec!["masked".to_owned(), text.to_owned()])
            }
            "same" => Ok(vec![text.to_owned(), "ignored".to_owned()]),
            "block" => Err(RunFailure::Blocked {
                detail: fixture(r#"{"error":"denied","status":400}"#),
            }),
            "plain" => Err(RunFailure::Blocked {
                detail: TemplateRecord::String("reason".to_owned()),
            }),
            "other" => Err(RunFailure::Blocked {
                detail: fixture(r#"{"error":2}"#),
            }),
            "fail" => Err(RunFailure::Failed {
                message: "oops".to_owned(),
            }),
            "unknown" => {
                assert_eq!(params.patterns, None);
                assert_eq!(params.blocked_words, None);
                assert_eq!(params.categories, None);
                assert_eq!(params.pattern_redaction_format, None);
                assert!(!params.default_on);
                Ok(Vec::new())
            }
            name => panic!("unsupported guardrail reached runner: {name}"),
        })
    }
}

const MIXED: &[u8] = br#"{"text":"original","guardrail_definitions":[
        {"guardrail_name":"mask","litellm_params":{"guardrail":"litellm_content_filter",
          "patterns":[{"name":"email"}],"blocked_words":["a"],"categories":{"any":1},
          "pattern_redaction_format":"<hidden>","default_on":true}},
        {"guardrail_name":"block","litellm_params":{"guardrail":"litellm_content_filter"}},
        {"guardrail_name":"plain","litellm_params":{"guardrail":"litellm_content_filter"}},
        {"guardrail_name":"other","litellm_params":{"guardrail":"litellm_content_filter"}},
        {"guardrail_name":"fail","litellm_params":{"guardrail":"litellm_content_filter"}},
        {"guardrail_name":"same","litellm_params":{"guardrail":"litellm_content_filter"}},
        {"litellm_params":{"guardrail":"litellm_content_filter"}}
    ]}"#;

#[tokio::test]
async fn preview_actions_in_order() {
    let request = decode_template_test(MIXED).unwrap();
    let results = TemplatePreview(Arc::new(Fake))
        .preview(request.guardrail_definitions, &request.text)
        .await
        .unwrap()
        .results;
    assert_eq!(overall_action(&results), Action::Blocked);
    let entries = results
        .iter()
        .map(|entry| {
            (
                entry.guardrail_name.as_str(),
                entry.action,
                entry.output_text.as_ref(),
                entry.details.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        [
            (
                "mask",
                Action::Masked,
                "masked",
                "Content was modified (masked)"
            ),
            ("block", Action::Blocked, "", "denied"),
            ("plain", Action::Blocked, "", "reason"),
            ("other", Action::Blocked, "", r#"{"error":2}"#),
            ("fail", Action::Error, "original", "oops"),
            ("same", Action::Passed, "original", "No issues detected"),
            ("unknown", Action::Passed, "original", "No issues detected")
        ]
    );
}

#[test]
fn overall_each_adjacent_priority_both_orders() {
    let mut entries = [
        Action::Passed,
        Action::Unsupported,
        Action::Error,
        Action::Masked,
        Action::Blocked,
    ]
    .map(|action| GuardrailTestResultEntry {
        guardrail_name: String::new(),
        action,
        output_text: Cow::Borrowed(""),
        details: String::new(),
    });
    assert_eq!(overall_action(&[]), Action::Passed);
    assert_eq!(overall_action(&entries[..1]), Action::Passed);
    assert_eq!(overall_action(&entries[..2]), Action::Unsupported);
    assert_eq!(overall_action(&entries[..3]), Action::Error);
    assert_eq!(overall_action(&entries[..4]), Action::Masked);
    assert_eq!(overall_action(&entries), Action::Blocked);
    entries.reverse();
    assert_eq!(overall_action(&entries), Action::Blocked);
    assert_eq!(overall_action(&entries[1..]), Action::Masked);
    assert_eq!(overall_action(&entries[2..]), Action::Error);
    assert_eq!(overall_action(&entries[3..]), Action::Unsupported);
}

#[tokio::test]
async fn preview_rejects_image_requests() {
    let request = ImageDescriptionRequest {
        model: String::new(),
        system_prompt: "",
        image_url: String::new(),
    };
    let error = TextOnly.describe(&request).await.unwrap_err();
    assert_eq!(error.to_string(), "template previews accept text only");
}

#[tokio::test]
async fn preview_real_temporary_filter() {
    let runner = classes::offline();
    let mut params = ContentFilterParams {
        guardrail_name: "temporary".to_owned(),
        patterns: Some(fixture(
            r#"[{"pattern_type":"regex","pattern":"abc","name":"letters","action":"MASK"}]"#,
        )),
        blocked_words: Some(fixture(r#"[{"keyword":"forbidden","action":"BLOCK"}]"#)),
        categories: Some(fixture("[]")),
        pattern_redaction_format: Some("<{pattern_name}>".to_owned()),
        default_on: false,
    };
    assert_eq!(runner.run(&params, "abc").await.unwrap(), ["<LETTERS>"]);
    assert_eq!(runner.run(&params, "clean").await.unwrap(), ["clean"]);
    let blocked = runner.run(&params, "forbidden").await.unwrap_err();
    assert!(
        matches!(blocked,RunFailure::Blocked{detail} if detail["error"]=="Content blocked: keyword 'forbidden' detected")
    );
    assert!(runner.by_name("temporary").await.is_none());
    params.patterns = Some(TemplateRecord::Bool(true));
    assert!(matches!(
        runner.run(&params, "abc").await,
        Err(RunFailure::Failed { .. })
    ));
    params.patterns = Some(fixture(r#"[{"pattern_type":"bogus","action":"MASK"}]"#));
    assert!(matches!(
        runner.run(&params, "abc").await,
        Err(RunFailure::Failed { .. })
    ));
}

#[test]
fn preview_classifies_http_only() {
    let failure = GuardrailFailure::Http {
        status: 400,
        detail: "stop".to_owned(),
    };
    assert!(matches!(RunFailure::from(failure),RunFailure::Blocked{detail} if detail=="stop"));
    let other = GuardrailFailure::Other("bad".to_owned());
    assert!(matches!(RunFailure::from(other),RunFailure::Failed{message} if message=="bad"));
}

async fn post(body: &str) -> (StatusCode, String) {
    let request = Request::post("/policy/templates/test")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let router = routes(
        TemplatePreview(Arc::new(Fake)),
        Arc::new(|message, _location| panic!("unexpected proxy failure {message}")),
    );
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn route_ordered_without_database() {
    let input = r#"{"guardrail_definitions":[
        {"guardrail_name":"external","litellm_params":{"guardrail":"vendor"}},
        {},{"guardrail_name":"fail","litellm_params":{"guardrail":"litellm_content_filter"}}
    ],"text":"original"}"#;
    let (status, result) = post(input).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        concat!(
            r#"{"overall_action":"error","results":["#,
            r#"{"guardrail_name":"external","action":"unsupported","output_text":"original","details":"Preview not available for guardrail type: vendor"},"#,
            r#"{"guardrail_name":"unknown","action":"unsupported","output_text":"original","details":"Preview not available for guardrail type: "},"#,
            r#"{"guardrail_name":"fail","action":"error","output_text":"original","details":"oops"}]}"#
        )
    );
    let (ok, empty) = post(r#"{"guardrail_definitions":[],"text":""}"#).await;
    assert_eq!(ok, StatusCode::OK);
    assert_eq!(empty, r#"{"overall_action":"passed","results":[]}"#);
}

#[rstest]
#[case::array(r#"[[],"t"]"#)]
#[case::missing_text(r#"{"guardrail_definitions":[]}"#)]
#[case::missing_list(r#"{"text":"t"}"#)]
#[case::text_type(r#"{"guardrail_definitions":[],"text":true}"#)]
#[case::not_array(r#"{"guardrail_definitions":{},"text":"t"}"#)]
#[case::number(r#"{"guardrail_definitions":[3],"text":"t"}"#)]
#[case::array_entry(r#"{"guardrail_definitions":[["n",{}]],"text":"t"}"#)]
#[case::name(r#"{"guardrail_definitions":[{"guardrail_name":2}],"text":"t"}"#)]
#[case::params(r#"{"guardrail_definitions":[{"litellm_params":[]}],"text":"t"}"#)]
#[case::kind(r#"{"guardrail_definitions":[{"litellm_params":{"guardrail":false}}],"text":"t"}"#)]
#[case::default(r#"{"guardrail_definitions":[{"litellm_params":{"default_on":"no"}}],"text":"t"}"#)]
#[tokio::test]
async fn route_validation(#[case] input: &str) {
    let (status, error) = post(input).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(error.starts_with(r#"{"detail":["#));
}

#[tokio::test]
async fn preview_ignores_non_preview_settings() {
    let request = decode_template_test(
        br#"{"text":"abc","guardrail_definitions":[
        {"guardrail_name":"mask","litellm_params":{"guardrail":"litellm_content_filter",
        "patterns":[{"pattern_type":"regex","pattern":"abc","name":"letters","action":"MASK"}],
        "guardrail_id":5,"policy_template":false,"severity_threshold":[],
        "event_hook":"bad","blocked_words_file":"does-not-exist","image_model":3,
        "competitor_intent_config":{"competitors":["abc"]}}},
        {"guardrail_name":"blocked","litellm_params":{"guardrail":"litellm_content_filter",
        "patterns":[{"pattern_type":"regex","pattern":"abc","name":"letters","action":"BLOCK"}]}}
    ]}"#,
    )
    .unwrap();
    let results = TemplatePreview(Arc::new(classes::offline()))
        .preview(request.guardrail_definitions, &request.text)
        .await
        .unwrap()
        .results;
    assert_eq!(results[0].action, Action::Masked);
    assert_eq!(results[0].output_text, "[LETTERS_REDACTED]");
    assert_eq!(results[1].action, Action::Blocked);
    assert_eq!(
        results[1].details,
        "Content blocked: letters pattern detected"
    );
}

#[tokio::test]
async fn preview_unsupported_and_unknown() {
    let request = decode_template_test(
        br#"{"text":"same","guardrail_definitions":[
        {"guardrail_name":"named","litellm_params":{"guardrail":"other"}},
        {},{"guardrail_name":"","litellm_params":{}}
    ]}"#,
    )
    .unwrap();
    let results = TemplatePreview(Arc::new(Fake))
        .preview(request.guardrail_definitions, &request.text)
        .await
        .unwrap()
        .results;
    assert_eq!(overall_action(&results), Action::Unsupported);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].guardrail_name, "named");
    assert_eq!(results[0].output_text, "same");
    assert_eq!(
        results[0].details,
        "Preview not available for guardrail type: other"
    );
    assert_eq!(results[1].guardrail_name, "unknown");
    assert_eq!(
        results[1].details,
        "Preview not available for guardrail type: "
    );
    assert_eq!(results[2].guardrail_name, "");
    assert_eq!(results[2].details, results[1].details);
}

#[test]
fn route_bounds_repeated_text() {
    let definitions = vec!["{}"; 1024].join(",");
    let input =
        |text: &str| format!(r#"{{"text":"{text}","guardrail_definitions":[{definitions}]}}"#);
    let mut text = "x".repeat(0x4000);
    let accepted = decode_template_test(input(&text).as_bytes()).unwrap();
    assert_eq!(accepted.guardrail_definitions.len(), 1024);
    text.push('x');
    decode_template_test(input(&text).as_bytes()).unwrap_err();
}

#[tokio::test]
async fn route_rejects_repeated_expanding_masks() {
    let definition = format!(
        r#"{{"litellm_params":{{"guardrail":"litellm_content_filter","patterns":[{{"pattern_type":"regex","pattern":"a","name":"letters","action":"MASK"}}],"pattern_redaction_format":"{}"}}}}"#,
        "x".repeat(1000)
    );
    let body = format!(
        r#"{{"text":"{}","guardrail_definitions":[{}]}}"#,
        "ab".repeat(900),
        vec![definition; 20].join(",")
    );
    let request = Request::post("/policy/templates/test")
        .body(Body::from(body))
        .unwrap();
    let router = routes(
        TemplatePreview(Arc::new(classes::offline())),
        Arc::new(|message, _location| panic!("unexpected proxy failure {message}")),
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let error = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        error.starts_with(
            r#"{"detail":[{"type":"value_error","loc":["body","guardrail_definitions"]"#
        )
    );
    assert!(error.contains("16777216"));
}

#[tokio::test]
async fn preview_counts_json_escaping_separators_and_envelope() {
    let preview = TemplatePreview(Arc::new(Fake));
    let input = br#"{"text":"","guardrail_definitions":[{},{},{}]}"#;
    let request = decode_template_test(input).unwrap();
    let empty = preview
        .preview(request.guardrail_definitions, "")
        .await
        .unwrap();
    let remaining = ApiLimits::default()
        .max_json_bytes
        .checked_sub(serde_json::to_vec(&empty).unwrap().len())
        .unwrap();
    let mut exact = decode_template_test(input).unwrap();
    let per_result = remaining.checked_div(3).unwrap();
    let text = format!("\n{}", "x".repeat(per_result.checked_sub(2).unwrap()));
    exact.guardrail_definitions[0]
        .guardrail_name
        .push_str(&"y".repeat(remaining.checked_rem(3).unwrap()));
    let answer = preview
        .preview(exact.guardrail_definitions, &text)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_vec(&answer).unwrap().len(),
        ApiLimits::default().max_json_bytes
    );
    let mut over = decode_template_test(input).unwrap();
    over.guardrail_definitions[0].guardrail_name = format!("{}x", answer.results[0].guardrail_name);
    preview
        .preview(over.guardrail_definitions, &text)
        .await
        .unwrap_err();
}

#[tokio::test]
async fn preview_stops_before_running_the_next_filter_over_budget() {
    let request = decode_template_test(
        br#"{"text":"","guardrail_definitions":[{},{},{},{"litellm_params":{"guardrail":"litellm_content_filter"}}]}"#,
    )
    .unwrap();
    // Each escaped control byte takes six JSON bytes. Reaching the final definition calls Fake.
    let text = "\0".repeat(0x0010_0000);
    let response = TemplatePreview(Arc::new(Fake))
        .preview(request.guardrail_definitions, &text)
        .await;
    assert!(response.unwrap_err().to_string().contains("16777216"));
}
