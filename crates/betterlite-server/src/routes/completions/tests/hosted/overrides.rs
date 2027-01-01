use std::time::Duration;

use crate::routes::tests::snapshot_over;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{reply::reply, server::serve as serve_http};
use betterlite_openai::output_limits::OUTPUT_TOKEN_LIMIT_MARKER;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    Captured, HOSTED_CHAT_REPLY, HOSTED_CHAT_STREAM, HOSTED_CHAT_STREAM_WITH_USAGE, exchange,
    sent_json, text_exchange,
};
use crate::routes::chat::call_hooks::tests::{exchanged, posted};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;

#[rstest]
#[case::unchanged("[]", Some(1024))]
#[case::null("null", Some(1024))]
#[case::nested(r#"["extra_body.thinking.budget_tokens"]"#, None)]
#[tokio::test]
async fn openai_thinking_stays_in_the_provider_body(
    #[case] drops: &str,
    #[case] budget: Option<i64>,
    #[values(false, true)] stream: bool,
) {
    let reply = if stream {
        HOSTED_CHAT_STREAM
    } else {
        HOSTED_CHAT_REPLY
    };
    let body = format!(
        r#"{{
            "model":"routed","prompt":"hello","allowed_openai_params":[],"stream":{stream},
            "extra_body":{{"thinking":{{"type":"enabled","budget_tokens":1024}}}},
            "additional_drop_params":{drops}
        }}"#
    );
    let (result, _test) = text_exchange("stepped", "openai/gpt-4o", "", &body, reply).await;
    let payload = sent_json(result);
    let thinking = &payload["thinking"];
    assert_eq!(thinking["type"], "enabled");
    assert_eq!(
        thinking.get("budget_tokens"),
        budget.map(JsonValue::from).as_ref()
    );
    assert!(payload.get("allowed_openai_params").is_none());
    assert!(payload.get("extra_body").is_none());
}

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
#[tokio::test]
async fn openai_overrides_preserve_output_limit_recovery(#[case] stream: bool) {
    let error = format!(r#"{{"error":{{"message":"{OUTPUT_TOKEN_LIMIT_MARKER}"}}}}"#);
    let response = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        &error,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app("openai/gpt-4o", served.address, "").await;
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","stream":{stream},"extra_body":{{"max_tokens":1}}}}"#
    );
    let answer = exchanged(app, posted("/v1/completions", &body), served).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let sent: JsonValue = serde_json::from_str(&answer.sent).unwrap();
    assert_eq!(sent["max_tokens"], 1_i64);
    assert!(answer.body.contains(r#""finish_reason":"length""#));
    assert_eq!(answer.body.contains("data: [DONE]"), stream);
    assert_eq!(answer.body.contains(r#""completion_tokens":0"#), !stream);
}

#[rstest]
#[case::requested(true)]
#[case::suppressed(false)]
#[tokio::test]
async fn openai_overrides_keep_the_stream_usage_choice(#[case] usage: bool) {
    let response = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        HOSTED_CHAT_STREAM_WITH_USAGE,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app("openai/gpt-4o", served.address, "").await;
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","stream":true,
        "stream_options":{{"include_usage":{usage}}},"extra_body":{{"temperature":1}}}}"#
    );
    let answer = exchanged(app, posted("/v1/completions", &body), served).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let sent: JsonValue = serde_json::from_str(&answer.sent).unwrap();
    assert_eq!(sent["temperature"], 1_i64);
    assert!(answer.body.contains("answer"));
    assert_eq!(answer.body.contains(r#""total_tokens":2"#), usage);
}

#[rstest]
#[case::openai("openai/gpt-4o")]
#[case::groq("groq/llama-3.1-8b-instant")]
#[tokio::test]
async fn explicit_provider_tags_survive_unless_dropped(
    #[case] model: &str,
    #[values("[]", r#"["tags"]"#, r#"["extra_body.tags"]"#)] drops: &str,
) {
    let body = format!(
        r#"{{
            "model":"routed","prompt":"hello","additional_drop_params":{drops},
            "extra_body":{{"tags":["provider-trace"],"id":"provider-id","vendor_flag":false,
            "api_version":"hidden","client_secret":"hidden","provider_affinity_header":"hidden"}}
        }}"#
    );
    let (result, _test) = text_exchange("stepped", model, "", &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    let tags = (drops == "[]").then(|| JsonValue::from(vec!["provider-trace"]));
    assert_eq!(payload.get("tags"), tags.as_ref());
    assert!(payload.get("api_version").is_none());
    assert!(payload.get("client_secret").is_none());
    assert!(payload.get("provider_affinity_header").is_none());
    assert_eq!(payload["id"], "provider-id");
    assert_eq!(payload["vendor_flag"], JsonValue::Bool(false));
    assert!(payload.get("extra_body").is_none());
}

#[rstest]
#[case::openai("openai/gpt-4o")]
#[case::groq("groq/llama-3.1-8b-instant")]
#[tokio::test]
async fn chat_body_overrides_mapped_temperature(
    #[case] model: &str,
    #[values(
        (r#"["echo","extra_body.details.hidden"]"#, "0.6"),
        (r#"["extra_body.temperature","echo","extra_body.details.hidden"]"#, "0.8"),
        (r#"["extra_body"]"#, "0.8")
    )]
    policy: (&str, &str),
) {
    let (drops, expected) = policy;
    let body = format!(
        r#"{{
        "model":"routed","prompt":"hello","temperature":0.8,
        "extra_body":{{"temperature":0.6,"echo":true,"details":{{"hidden":true,"keep":true}},
        "model":"hidden","base_model":"hidden","allowed_openai_params":["stop"],"drop_params":true}},
        "additional_drop_params":{drops}
    }}"#
    );
    let (result, _test) = text_exchange("stepped", model, "", &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(
        payload["temperature"],
        serde_json::from_str::<JsonValue>(expected).unwrap()
    );
    check_body_drops(&payload, drops);
}

fn check_body_drops(payload: &JsonValue, drops: &str) {
    assert_ne!(payload["model"], "hidden");
    assert!(payload.get("base_model").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
    assert!(payload.get("drop_params").is_none());
    assert!(payload.get("extra_body").is_none());
    assert!(payload.get("echo").is_none());
    assert_eq!(
        payload.get("details").is_some(),
        drops != r#"["extra_body"]"#
    );
    if let Some(details) = payload.get("details") {
        assert_eq!(details["keep"], JsonValue::Bool(true));
        assert!(details.get("hidden").is_none());
    }
}

#[rstest]
#[case::configured("", 1)]
#[case::cleared(r#","additional_drop_params":[]"#, 0)]
#[tokio::test]
async fn openai_body_respects_the_effective_drop_list(
    #[case] supplied: &str,
    #[case] expected: i64,
) {
    let extra = "      extra_body: {temperature: 0}\n      additional_drop_params: [extra_body.temperature]\n";
    let body = format!(r#"{{"model":"routed","prompt":"hi","temperature":1{supplied}}}"#);
    let (result, _test) =
        text_exchange("stepped", "openai/gpt-4o", extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["temperature"], expected);
    assert!(payload.get("additional_drop_params").is_none());
}

#[rstest]
#[case::validation_only("[]", None)]
#[case::explicit(r#"["reasoning_effort"]"#, Some("low"))]
#[tokio::test]
async fn perplexity_maps_only_deployment_names(
    #[case] allowed: &str,
    #[case] expected: Option<&str>,
) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","base_model":"sonar-reasoning","reasoning_effort":"low","allowed_openai_params":{allowed}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "perplexity/sonar", "", &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(
        payload.get("reasoning_effort"),
        expected.map(JsonValue::from).as_ref()
    );
    assert!(payload.get("allowed_openai_params").is_none());
    assert!(payload.get("base_model").is_none());
}

#[rstest]
#[case::openai("openai/gpt-4o")]
#[case::groq("groq/llama-3.1-8b-instant")]
#[tokio::test]
async fn chat_body_temperature_without_standard_input(
    #[case] model: &str,
    #[values("bare", "stepped")] route: &str,
) {
    let body = r#"{"model":"routed","prompt":"hello","extra_body":{"temperature":0.6}}"#;
    let (result, _test) = text_exchange(route, model, "", body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(
        payload["temperature"],
        serde_json::from_str::<JsonValue>("0.6").unwrap()
    );
    assert!(payload.get("extra_body").is_none());
    assert!(payload.get("_text_openai_overrides").is_none());
}

#[rstest]
#[case::override_depth(r#"{"logprobs":true}"#, JsonValue::Bool(true))]
#[case::override_flag(r#"{"logprobs":false}"#, JsonValue::Bool(false))]
#[case::keep_depth(r#"{"temperature":1}"#, JsonValue::from(3_i64))]
#[case::plain("{}", JsonValue::from(3_i64))]
#[tokio::test]
async fn openai_text_logprobs_overrides(
    #[case] extra: &str,
    #[case] expected: JsonValue,
    #[values(false, true)] stream: bool,
    #[values("bare", "stepped")] route: &str,
) {
    let reply = if stream {
        HOSTED_CHAT_STREAM
    } else {
        HOSTED_CHAT_REPLY
    };
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","stream":{stream},"logprobs":3,"extra_body":{extra}}}"#
    );
    let (result, _test) = text_exchange(route, "openai/gpt-4o", "", &body, reply).await;
    let payload = sent_json(result);
    assert_eq!(payload["logprobs"], expected);
    assert!(payload.get("extra_body").is_none());
    assert!(payload.get("_text_openai_overrides").is_none());
}

#[rstest]
#[case::flat("logprobs", None)]
#[case::provider("extra_body.logprobs", Some(3_i64))]
#[case::whole("extra_body", Some(3_i64))]
#[tokio::test]
async fn openai_text_logprobs_drops(#[case] path: &str, #[case] depth: Option<i64>) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","logprobs":3,
        "extra_body":{{"logprobs":true}},"additional_drop_params":["{path}"]}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "openai/gpt-4o", "", &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload.get("logprobs"), depth.map(JsonValue::from).as_ref());
    assert!(payload.get("additional_drop_params").is_none());
}

#[rstest]
#[case::configured("", false, Ok(Some(3)))]
#[case::allowed_while_dropping("", true, Ok(Some(3)))]
#[case::caller_clears(r#","allowed_openai_params":[]"#, false, Err("logprobs"))]
#[case::unrelated(r#","allowed_openai_params":["temperature"]"#, false, Err("logprobs"))]
#[case::unsupported_dropped(r#","allowed_openai_params":[]"#, true, Ok(None))]
#[case::named_drop(
    r#","allowed_openai_params":[],"additional_drop_params":["logprobs"]"#,
    false,
    Ok(None)
)]
#[tokio::test]
async fn openai_o_series_logprobs_policy(
    #[case] supplied: &str,
    #[case] drop_params: bool,
    #[case] expected: Result<Option<i64>, &str>,
    #[values(false, true)] stream: bool,
) {
    let response = if stream {
        HOSTED_CHAT_STREAM
    } else {
        HOSTED_CHAT_REPLY
    };
    let extra = "      allowed_openai_params: [logprobs]\n";
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","stream":{stream},"logprobs":3,
        "drop_params":{drop_params}{supplied}}}"#
    );
    let (result, _test) = text_exchange("stepped", "openai/o3-mini", extra, &body, response).await;
    check_depth(result, expected);
}

#[rstest]
#[case::active("gpt-5.5", "", false, Err("logprobs"))]
#[case::remaining_top_p(
    "gpt-5.5",
    r#","top_p":0.5,"additional_drop_params":["logprobs"]"#,
    false,
    Err("top_p")
)]
#[case::active_drop("gpt-5.5", "", true, Ok(None))]
#[case::allowlisted(
    "gpt-5.5",
    r#","allowed_openai_params":["logprobs"]"#,
    false,
    Err("logprobs")
)]
#[case::allowlisted_drop("gpt-5.5", r#","allowed_openai_params":["logprobs"]"#, true, Ok(None))]
#[case::explicit_none("gpt-5.5", r#","reasoning_effort":"none""#, false, Ok(Some(3)))]
#[case::default_none("gpt-5.1", "", false, Ok(Some(3)))]
#[case::active_effort("gpt-5.1", r#","reasoning_effort":"high""#, false, Err("logprobs"))]
#[case::effort_dropped(
    "gpt-5.5",
    r#","reasoning_effort":"none","additional_drop_params":["reasoning_effort"]"#,
    false,
    Err("logprobs")
)]
#[case::caller_hint(
    "gpt-5",
    r#","base_model":"gpt-5.1","allowed_openai_params":[]"#,
    false,
    Ok(None)
)]
#[case::deployment_hint("gpt-5", r#","allowed_openai_params":[]"#, false, Ok(None))]
#[case::hint_allowlisted(
    "gpt-5",
    r#","allowed_openai_params":["logprobs"]"#,
    false,
    Ok(Some(3))
)]
#[tokio::test]
async fn openai_gpt5_logprobs_policy(
    #[case] model: &str,
    #[case] supplied: &str,
    #[case] drop_params: bool,
    #[case] expected: Result<Option<i64>, &str>,
    #[values(false, true)] stream: bool,
) {
    let response = if stream {
        HOSTED_CHAT_STREAM
    } else {
        HOSTED_CHAT_REPLY
    };
    let extra = if model == "gpt-5" && !supplied.contains("base_model") {
        "      base_model: gpt-5.1\n"
    } else {
        ""
    };
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","stream":{stream},"logprobs":3,
        "drop_params":{drop_params}{supplied}}}"#
    );
    let (result, _test) = text_exchange(
        "stepped",
        &format!("openai/{model}"),
        extra,
        &body,
        response,
    )
    .await;
    check_depth(result, expected);
}

#[rstest]
#[case::active("high", None)]
#[case::disabled("none", Some(3_i64))]
#[tokio::test]
async fn gpt5_sampling_respects_deployment_effort(
    #[case] effort: &str,
    #[case] depth: Option<i64>,
) {
    let extra = format!("      reasoning_effort: '{effort}'\n");
    let body = r#"{"model":"routed","prompt":"hi","logprobs":3,"top_p":0.5,"top_logprobs":2,"drop_params":true}"#;
    let (result, _test) =
        text_exchange("stepped", "openai/gpt-5.5", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload.get("logprobs"), depth.map(JsonValue::from).as_ref());
    assert_eq!(payload.get("top_p").is_some(), depth.is_some());
    assert_eq!(payload.get("top_logprobs").is_some(), depth.is_some());
    assert_eq!(payload["reasoning_effort"], effort);
}

#[rstest]
#[case::xhigh("gpt-5.1", "xhigh", "1", false, true)]
#[case::minimal("gpt-5.1", "minimal", "1", false, true)]
#[case::high_temperature("gpt-5.1", "high", "0.5", true, false)]
#[case::high_neutral("gpt-5.1", "high", "1", true, true)]
#[tokio::test]
async fn gpt5_checks_effort_and_temperature(
    #[case] model: &str,
    #[case] effort: &str,
    #[case] temperature: &str,
    #[case] keep_effort: bool,
    #[case] keep_temperature: bool,
) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","logprobs":3,"reasoning_effort":"{effort}",
        "temperature":{temperature},"allowed_openai_params":["temperature"],"drop_params":true}}"#
    );
    let (result, _test) = text_exchange(
        "stepped",
        &format!("openai/{model}"),
        "",
        &body,
        HOSTED_CHAT_REPLY,
    )
    .await;
    let payload = sent_json(result);
    assert_eq!(
        payload.get("reasoning_effort"),
        keep_effort.then(|| JsonValue::from(effort)).as_ref()
    );
    assert_eq!(
        payload.get("temperature"),
        keep_temperature
            .then(|| serde_json::from_str::<JsonValue>(temperature).unwrap())
            .as_ref()
    );
    assert!(payload.get("logprobs").is_none());
}

#[rstest]
#[case::response_format(
    "gpt-4",
    "gpt-4o",
    r#""response_format":{"type":"json_object"}"#,
    "response_format"
)]
#[case::top_p("gpt-5", "gpt-5.1", r#""top_p":0.5"#, "top_p")]
#[case::mixed_case_hint(
    "gpt-4",
    "GPT-4",
    r#""response_format":{"type":"json_object"}"#,
    "response_format"
)]
#[tokio::test]
async fn openai_base_model_admits_without_mapping(
    #[case] model: &str,
    #[case] hint: &str,
    #[case] parameter: &str,
    #[case] field: &str,
    #[values("bare", "stepped")] route: &str,
) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","base_model":"{hint}",
        "allowed_openai_params":[],"drop_params":false,{parameter}}}"#
    );
    let (result, _test) = text_exchange(
        route,
        &format!("openai/{model}"),
        "",
        &body,
        HOSTED_CHAT_REPLY,
    )
    .await;
    let payload = sent_json(result);
    assert!(payload.get(field).is_none());
    assert!(payload.get("base_model").is_none());
}

#[tokio::test]
async fn gpt5_sampling_checked_without_logprobs() {
    let body = r#"{"model":"routed","prompt":"hi","top_p":0.5,"drop_params":false}"#;
    let (result, _test) =
        text_exchange("stepped", "openai/gpt-5.5", "", body, HOSTED_CHAT_REPLY).await;
    check_depth(result, Err("top_p"));
}

const ALIASED: &str = r#"{
    "gpt-5":{"litellm_provider":"openai","mode":"chat","supports_none_reasoning_effort":false},
    "gpt-5.1":{"litellm_provider":"openai","mode":"chat",
               "supports_none_reasoning_effort":true,"aliases":["gpt-5-hint"]}
}"#;

const QUALIFIED_ALIAS: &str = r#"{
    "gpt-5":{"litellm_provider":"openai","mode":"chat","supports_none_reasoning_effort":false},
    "gpt-5.1":{"litellm_provider":"openai","mode":"chat",
               "supports_none_reasoning_effort":true,"aliases":["openai/gpt-5-hint"]},
    "openai/gpt-5.1":{"litellm_provider":"openai","mode":"chat","supports_none_reasoning_effort":false}
}"#;

const FINE_TUNED: &str = r#"{
    "gpt-5":{"litellm_provider":"openai","mode":"chat","supports_none_reasoning_effort":false},
    "ft:gpt-5.1":{"litellm_provider":"openai","mode":"chat","supports_none_reasoning_effort":true}
}"#;

#[rstest]
#[case::bare("gpt-5-hint", ALIASED, Ok(None))]
#[case::qualified("openai/gpt-5-hint", ALIASED, Ok(None))]
#[case::dated_qualified("openai/gpt-5-hint-2026-01-02", ALIASED, Ok(None))]
#[case::dated_bare("gpt-5-hint-2026-01-02", ALIASED, Err("logprobs"))]
#[case::alias_row_wins("openai/gpt-5-hint-2026-01-02", QUALIFIED_ALIAS, Ok(None))]
#[case::fine_tuned("openai/ft:gpt-5.1:org:custom:id", FINE_TUNED, Ok(None))]
#[case::fine_tuned_search("openai/ft:gpt-5.1:org:search:id", FINE_TUNED, Err("logprobs"))]
#[tokio::test]
async fn openai_alias_admits_logprobs_without_mapping(
    #[case] hint: &str,
    #[case] catalog: &str,
    #[case] expected: Result<Option<i64>, &str>,
) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app("openai/gpt-5", served.address, "").await;
    let snapshot = super::azure::catalog_snapshot(catalog);
    state.executor.model_cost.store(snapshot);
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","logprobs":3,"base_model":"{hint}",
        "allowed_openai_params":[],"drop_params":false}}"#
    );
    check_depth(
        exchange(app, posted("/v1/completions", &body), served).await,
        expected,
    );
}

#[tokio::test]
async fn openai_qualified_alias_deployment_keeps_sampling() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app("openai/gpt-5", served.address, "").await;
    let snapshot = super::azure::catalog_snapshot(
        r#"{
        "gpt-5":{"litellm_provider":"openai","mode":"chat","supports_none_reasoning_effort":false},
        "gpt-5.1":{"litellm_provider":"openai","mode":"chat",
                   "supports_none_reasoning_effort":true,"aliases":["openai/gpt-5"]}
    }"#,
    );
    state.executor.model_cost.store(snapshot);
    let body = r#"{"model":"routed","prompt":"hi","logprobs":3,"base_model":"gpt-5.1",
        "reasoning_effort":"none","allowed_openai_params":[],"drop_params":false}"#;
    let result = exchange(app, posted("/v1/completions", body), served).await;
    let payload = sent_json(result);
    assert_eq!(payload["logprobs"], 3_i64);
    assert_eq!(payload["reasoning_effort"], "none");
    assert!(payload.get("base_model").is_none());
}

#[rstest]
#[case::qualified_disabled(false, false)]
#[case::qualified_enabled(true, true)]
#[tokio::test]
async fn openai_o_series_reads_the_qualified_schema_flag(
    #[case] qualified: bool,
    #[case] forwarded: bool,
) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app("openai/o3-mini", served.address, "").await;
    let catalog = format!(
        r#"{{
        "openai/o3-mini":{{"litellm_provider":"openai","mode":"chat","supports_response_schema":{qualified}}},
        "o3-mini":{{"litellm_provider":"openai","mode":"chat","supports_response_schema":true}},
        "gpt-4o":{{"litellm_provider":"openai","mode":"chat","supports_response_schema":true}}
    }}"#
    );
    let snapshot = super::azure::catalog_snapshot(&catalog);
    state.executor.model_cost.store(snapshot);
    let body = r#"{"model":"routed","prompt":"hi","base_model":"gpt-4o",
        "response_format":{"type":"json_object"},"allowed_openai_params":[],"drop_params":false}"#;
    let payload = sent_json(exchange(app, posted("/v1/completions", body), served).await);
    assert_eq!(
        payload.get("response_format").is_some(),
        forwarded,
        "{payload}"
    );
    assert!(payload.get("base_model").is_none());
}

#[rstest]
#[case::rejected(false)]
#[case::dropped(true)]
#[tokio::test]
async fn openai_o_series_maps_before_restoring_allowlist(
    #[case] drop_params: bool,
    #[values(false, true)] stream: bool,
    #[values(None, Some(3_i64))] depth: Option<i64>,
) {
    let response = if stream {
        HOSTED_CHAT_STREAM
    } else {
        HOSTED_CHAT_REPLY
    };
    let logprobs = depth.map_or_else(String::new, |count| format!(r#","logprobs":{count}"#));
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","stream":{stream},"temperature":0.5,"max_tokens":42,
        "allowed_openai_params":["logprobs","temperature","max_tokens"],
        "drop_params":{drop_params}{logprobs}}}"#
    );
    let (result, _test) = text_exchange("stepped", "openai/o3-mini", "", &body, response).await;
    if !drop_params {
        check_depth(result, Err("temperature"));
        return;
    }
    let payload = sent_json(result);
    assert_eq!(payload.get("logprobs"), depth.map(JsonValue::from).as_ref());
    assert_eq!(payload["max_completion_tokens"], 42_i64);
    assert!(payload.get("max_tokens").is_none(), "{payload}");
    assert!(payload.get("temperature").is_none(), "{payload}");
}

#[rstest]
#[case::neutral_temperature(r#","temperature":1"#)]
#[case::no_temperature("")]
#[tokio::test]
async fn openai_o_series_keeps_neutral_temperature(#[case] supplied: &str) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","logprobs":3,"max_tokens":42,
        "allowed_openai_params":["logprobs"],"drop_params":false{supplied}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "openai/o3-mini", "", &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload.get("temperature").is_some(), !supplied.is_empty());
    assert_eq!(payload["max_completion_tokens"], 42_i64);
    assert!(payload.get("max_tokens").is_none(), "{payload}");
}

#[rstest]
#[case::extra_body(r#","extra_body":{}"#)]
#[case::plain("")]
#[tokio::test]
async fn openai_gpt5_search_maps_max_tokens(
    #[case] supplied: &str,
    #[values("bare", "stepped")] route: &str,
) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","max_tokens":42,"allowed_openai_params":["max_tokens"]{supplied}}}"#
    );
    let model = "openai/gpt-5-search-api";
    let (result, _test) = text_exchange(route, model, "", &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["max_completion_tokens"], 42_i64);
    assert!(payload.get("max_tokens").is_none(), "{payload}");
    assert!(payload.get("allowed_openai_params").is_none());
}

#[rstest]
#[case::caller(
    r#","additional_drop_params":["max_completion_tokens","vendor_flag"]"#,
    ""
)]
#[case::deployment(
    "",
    "      additional_drop_params: [max_completion_tokens, vendor_flag]\n"
)]
#[tokio::test]
async fn openai_named_drops_precede_token_mapping(#[case] supplied: &str, #[case] extra: &str) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","max_tokens":42,
        "extra_body":{{"vendor_flag":true,"vendor_kept":1}}{supplied}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "openai/gpt-5.1", extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["max_completion_tokens"], 42_i64);
    assert!(payload.get("max_tokens").is_none(), "{payload}");
    assert!(payload.get("vendor_flag").is_none(), "{payload}");
    assert_eq!(payload["vendor_kept"], 1_i64);
    assert!(payload.get("additional_drop_params").is_none());
}

#[rstest]
#[case::rejected(false, Err("logprobs"))]
#[case::dropped(true, Ok(None))]
#[tokio::test]
async fn openai_o_series_keeps_membership_after_reload(
    #[case] drop_params: bool,
    #[case] expected: Result<Option<i64>, &str>,
) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app("openai/o3-mini", served.address, "").await;
    let first = r#"{"model":"routed","prompt":"before","logprobs":3,"allowed_openai_params":[],"drop_params":false}"#;
    let refused = app
        .clone()
        .oneshot(posted("/v1/completions", first))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    state.executor.model_cost.store(snapshot_over("{}"));
    let body = format!(
        r#"{{"model":"routed","prompt":"after","logprobs":3,"allowed_openai_params":[],"drop_params":{drop_params}}}"#
    );
    check_depth(
        exchange(app, posted("/v1/completions", &body), served).await,
        expected,
    );
}

fn check_depth(result: Result<Captured, String>, expected: Result<Option<i64>, &str>) {
    match expected {
        Err(name) => {
            let Err(answer) = result else {
                panic!("unsupported logprobs reached the provider");
            };
            let refused: JsonValue = serde_json::from_str(&answer).unwrap();
            let error = &refused["error"];
            assert!(error["message"].as_str().unwrap().contains(name));
            assert_eq!(error["type"], "None");
            assert_eq!(error.get("param"), Some(&JsonValue::Null));
            assert_eq!(error["code"], "400");
        }
        Ok(depth) => {
            let payload = sent_json(result);
            assert_eq!(payload.get("logprobs"), depth.map(JsonValue::from).as_ref());
            assert!(payload.get("base_model").is_none());
            assert!(payload.get("allowed_openai_params").is_none());
            assert!(payload.get("drop_params").is_none());
        }
    }
}
