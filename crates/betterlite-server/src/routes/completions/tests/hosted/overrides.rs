use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::{HOSTED_CHAT_REPLY, HOSTED_CHAT_STREAM, sent_json, text_exchange};

#[rstest]
#[case::unchanged("[]", Some(1024))]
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
