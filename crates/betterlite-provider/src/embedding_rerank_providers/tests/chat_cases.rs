use rstest::rstest;
use uuid::Uuid;

use super::*;
#[test]
fn cohere_v2_chat_strips_the_version_prefix_and_frames_the_request() {
    let prepared = ChatFixture::new("v2/v2/command-r").prepared();
    assert_eq!(url_of(&prepared), "https://api.cohere.com/v2/chat");
    let body = body_of(&prepared);
    assert_eq!(text_field(&body, "model").as_deref(), Some("command-r"));
    let messages = items_field(&body, "messages");
    let first = messages[0].as_object().unwrap();
    assert_eq!(text_field(first, "content").as_deref(), Some("hi"));
    assert_eq!(
        header_of(&prepared, "authorization").as_deref(),
        Some("Bearer key")
    );
    assert_eq!(
        header_of(&prepared, "request-source").as_deref(),
        Some("unspecified:litellm")
    );
    assert_eq!(
        header_of(&prepared, "accept").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        header_of(&prepared, "content-type").as_deref(),
        Some("application/json")
    );
}

#[test]
fn cohere_v1_chat_keeps_its_model_and_sends_a_message() {
    let prepared = ChatFixture::new("v1/command-r").prepared();
    assert_eq!(url_of(&prepared), "https://api.cohere.ai/v1/chat");
    let body = body_of(&prepared);
    assert_eq!(text_field(&body, "message").as_deref(), Some("hi"));
    assert!(body.get("model").is_none());
    assert!(body.get("messages").is_none());
}

#[test]
fn the_chat_base_falls_through_the_globals_and_then_the_route_default() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.settings.api_base = Some(String::from("https://litellm/v1/chat"));
    fixture.setup.settings.cohere_api_base = Some(String::from("https://cohere/v1/chat"));
    assert_eq!(url_of(&fixture.prepared()), "https://litellm/v1/chat");
    fixture.setup.settings.api_base = None;
    assert_eq!(url_of(&fixture.prepared()), "https://cohere/v1/chat");
    fixture.setup.settings.cohere_api_base = None;
    assert_eq!(
        url_of(&fixture.prepared()),
        "https://api.cohere.com/v2/chat"
    );
    fixture.setup.api_base = Some(String::from("https://explicit/v1/chat"));
    fixture.setup.settings.api_base = Some(String::from("https://litellm/v1/chat"));
    fixture.setup.settings.cohere_api_base = Some(String::from("https://cohere/v1/chat"));
    assert_eq!(url_of(&fixture.prepared()), "https://explicit/v1/chat");
}

#[test]
fn the_chat_key_falls_through_the_globals_in_order() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.api_key = Some(key(""));
    fixture.setup.settings.cohere_key = Some(key("first"));
    assert_eq!(
        header_of(&fixture.prepared(), "authorization").as_deref(),
        Some("Bearer first")
    );
    fixture.setup.settings.cohere_key = Some(key(""));
    fixture.setup.settings.cohere_api_key = Some(key("second"));
    assert_eq!(
        header_of(&fixture.prepared(), "authorization").as_deref(),
        Some("Bearer second")
    );
    fixture.setup.settings.cohere_api_key = Some(key(""));
    fixture.setup.settings.co_api_key = Some(key("third"));
    assert_eq!(
        header_of(&fixture.prepared(), "authorization").as_deref(),
        Some("Bearer third")
    );
    fixture.setup.settings.co_api_key = Some(key(""));
    fixture.setup.settings.api_key = Some(key("last"));
    assert_eq!(
        header_of(&fixture.prepared(), "authorization").as_deref(),
        Some("Bearer last")
    );
    fixture.setup.settings.api_key = Some(key(""));
    assert!(header_of(&fixture.prepared(), "authorization").is_none());
    fixture.setup.api_key = None;
    fixture.setup.settings.api_key = None;
    assert!(header_of(&fixture.prepared(), "authorization").is_none());
    fixture.setup.api_key = Some(key("explicit"));
    assert_eq!(
        header_of(&fixture.prepared(), "authorization").as_deref(),
        Some("Bearer explicit")
    );
}

#[test]
fn caller_headers_win_over_the_globals_and_extra_headers_overlay() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.settings.headers = headers(&[("x-global", "global"), ("x-shared", "global")]);
    fixture.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-call":"call","x-shared":"call"}}"#,
    )
    .unwrap();
    fixture.setup.extra = headers(&[("x-extra", "extra"), ("x-shared", "extra")]);
    let prepared = fixture.prepared();
    assert_eq!(header_of(&prepared, "x-call").as_deref(), Some("call"));
    assert_eq!(header_of(&prepared, "x-extra").as_deref(), Some("extra"));
    assert_eq!(header_of(&prepared, "x-shared").as_deref(), Some("extra"));
    assert!(header_of(&prepared, "x-global").is_none());
}

#[test]
fn an_empty_caller_headers_map_falls_back_to_the_globals_and_extra_headers() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.settings.headers = headers(&[("x-global", "global")]);
    fixture.request =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}],"headers":{}}"#)
            .unwrap();
    fixture.setup.extra = headers(&[("x-extra", "extra")]);
    let prepared = fixture.prepared();
    assert_eq!(header_of(&prepared, "x-global").as_deref(), Some("global"));
    assert_eq!(header_of(&prepared, "x-extra").as_deref(), Some("extra"));
}

#[test]
fn extra_headers_are_merged_over_the_globals_when_no_caller_headers_arrive() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.settings.headers = headers(&[("x-global", "global"), ("x-shared", "global")]);
    fixture.setup.extra = headers(&[("x-extra", "extra"), ("x-shared", "extra")]);
    let prepared = fixture.prepared();
    assert_eq!(header_of(&prepared, "x-extra").as_deref(), Some("extra"));
    assert_eq!(header_of(&prepared, "x-global").as_deref(), Some("global"));
    assert_eq!(header_of(&prepared, "x-shared").as_deref(), Some("extra"));
}

#[test]
fn cohere_chat_overwrites_the_framing_headers() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"Request-Source":"caller","accept":"text/plain"}}"#,
    )
    .unwrap();
    let prepared = fixture.prepared();
    assert_eq!(
        header_of(&prepared, "request-source").as_deref(),
        Some("unspecified:litellm")
    );
    assert_eq!(
        header_of(&prepared, "accept").as_deref(),
        Some("application/json")
    );
}

#[test]
fn cohere_chat_sends_the_supplied_headers() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.settings.headers = headers(&[("x-global", "global")]);
    fixture.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
    )
    .unwrap();
    let prepared = fixture.prepared();
    assert_eq!(header_of(&prepared, "x-body").as_deref(), Some("one"));
    assert_eq!(header_of(&prepared, "x-shared").as_deref(), Some("extra"));
    assert_eq!(header_of(&prepared, "x-extra").as_deref(), Some("two"));
    assert!(header_of(&prepared, "x-global").is_none());
    let body = body_of(&prepared);
    assert!(body.get("headers").is_none());
    assert!(body.get("extra_headers").is_none());
}

#[rstest]
#[case::upper_first("X-Trace", "x-trace")]
#[case::lower_first("x-trace", "X-Trace")]
fn cohere_chat_keeps_both_spellings_of_a_differently_cased_header(
    #[case] first: &str,
    #[case] second: &str,
) {
    let mut fixture = ChatFixture::new("command-r");
    let body = format!(
        r#"{{"messages":[{{"role":"user","content":"hi"}}],"headers":{{"{first}":"body"}},"extra_headers":{{"{second}":"extra"}}}}"#
    );
    fixture.request = ChatRequest::parse(body.as_bytes()).unwrap();
    let prepared = fixture.prepared();
    let values: Vec<&str> = prepared
        .0
        .headers
        .get_all("x-trace")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, vec!["body", "extra"]);
}

#[test]
fn cohere_chat_redacts_caller_api_keys_and_mixed_case_authorization() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-api-key":"cohere-api-sentinel","aUtHoRiZaTiOn":"Bearer mixed-sentinel"}}"#,
    )
    .unwrap();
    let prepared = fixture.prepared();
    assert_eq!(
        header_of(&prepared, "x-api-key").as_deref(),
        Some("cohere-api-sentinel")
    );
    assert!(
        prepared
            .0
            .headers
            .get("authorization")
            .unwrap()
            .is_sensitive()
    );
    let printed = format!("{prepared:?}");
    assert!(!printed.contains("cohere-api-sentinel"), "{printed}");
    assert!(!printed.contains("mixed-sentinel"), "{printed}");
}

#[test]
fn cohere_chat_uses_common_headers_when_the_request_has_none() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.setup.headers = Some(headers(&[
        ("x-common", "from-common"),
        ("x-shared", "common"),
    ]));
    fixture.setup.extra = headers(&[("x-extra", "extra"), ("x-shared", "extra")]);
    let prepared = fixture.prepared();
    assert_eq!(
        header_of(&prepared, "x-common").as_deref(),
        Some("from-common")
    );
    assert_eq!(header_of(&prepared, "x-extra").as_deref(), Some("extra"));
    assert_eq!(header_of(&prepared, "x-shared").as_deref(), Some("extra"));
}

#[test]
fn a_stream_request_sends_the_stream_flag() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.stream = true;
    assert_eq!(
        flag_field(&body_of(&fixture.prepared()), "stream"),
        Some(true)
    );
    // map_openai_params copies the route's stream flag, and a buffered call answers false whatever the body said
    let mut buffered = ChatFixture::new("command-r");
    buffered.request =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#)
            .unwrap();
    assert_eq!(
        flag_field(&body_of(&buffered.prepared()), "stream"),
        Some(false)
    );
    assert_eq!(
        flag_field(
            &body_of(&ChatFixture::new("command-r").prepared()),
            "stream"
        ),
        Some(false)
    );
}

#[test]
fn null_passthrough_fields_never_reach_the_body() {
    let mut fixture = ChatFixture::new("command-r");
    fixture.request =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}],"custom":null}"#)
            .unwrap();
    assert!(body_of(&fixture.prepared()).get("custom").is_none());
    // an unset typed field serializes as null, so the mapping must drop it before the family sees it
    assert!(
        body_of(&ChatFixture::new("command-r").prepared())
            .get("temperature")
            .is_none()
    );
}

#[rstest]
#[case::v2("command-r")]
#[case::v1("v1/command-r")]
fn a_parameter_the_caller_set_reaches_the_body(#[case] model: &str) {
    let mut fixture = ChatFixture::new(model);
    fixture.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"max_tokens":16,"n":2}"#,
    )
    .unwrap();
    let body = body_of(&fixture.prepared());
    assert_eq!(number_field(&body, "max_tokens"), Some(16), "{model}");
    assert_eq!(number_field(&body, "num_generations"), Some(2), "{model}");
}

#[test]
fn a_non_cohere_provider_prepares_no_chat() {
    let mut fixture = ChatFixture::new("voyage-3");
    fixture.setup.provider = ProviderId::Voyage;
    assert!(matches!(
        fixture.prepare(),
        Err(FamilyError::UnknownProvider { provider }) if provider == "voyage"
    ));
}
#[test]
fn a_cohere_v1_reply_is_decoded() {
    let prepared = ChatFixture::new("v1/command-r").prepared();
    let reply = chat_answer(decode(&prepared, 200, V1_CHAT_REPLY).unwrap());
    assert_eq!(reply.object, "chat.completion");
    assert_eq!(reply.choices[0].message.content.as_deref(), Some("hello"));
    assert_eq!(reply.model, "v1/command-r");
    assert!(reply.id.starts_with("chatcmpl-"));
}

// LiteLLM's v1 transform names a call call_{generation_id} and keeps the name the reply carried
#[test]
fn a_cohere_v1_tool_call_reply_is_decoded() {
    let prepared = ChatFixture::new("v1/command-r").prepared();
    let reply = r#"{"text":"","tool_calls":[{"name":"lookup","parameters":{"city":"Oslo"},"generation_id":"g1"}]}"#;
    let answer = chat_answer(decode(&prepared, 200, reply).unwrap());
    let calls = answer.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(calls[0].id, "call_g1");
    assert_eq!(calls[0].function.name.as_deref(), Some("lookup"));
}

#[test]
fn a_cohere_v2_reply_is_decoded() {
    let prepared = ChatFixture::new("v2/command-r").prepared();
    let reply = chat_answer(decode(&prepared, 200, V2_CHAT_REPLY).unwrap());
    assert_eq!(reply.choices[0].message.content.as_deref(), Some("hello"));
    assert_eq!(reply.model, "command-r");
    assert_eq!(reply.usage.prompt_tokens, 1);
    assert_eq!(reply.usage.completion_tokens, 2);
    assert_eq!(reply.usage.total_tokens, 3);
}

// LiteLLM's v2 decoder mints a uuid for a tool call whose declaration left the id out
#[test]
fn a_v2_reply_mints_the_missing_tool_call_id() {
    let prepared = ChatFixture::new("v2/command-r").prepared();
    let reply = r#"{"message":{"tool_calls":[{"id":"call-1","type":"function","function":{"name":"f","arguments":"{}"}},{"type":"function","function":{"name":"g","arguments":"{}"}}]},"usage":{"tokens":{"input_tokens":1,"output_tokens":2}}}"#;
    let answer = chat_answer(decode(&prepared, 200, reply).unwrap());
    let calls = answer.choices[0].message.tool_calls.clone().unwrap();
    assert_eq!(calls[0].id, "call-1");
    Uuid::parse_str(&calls[1].id).unwrap();
}
