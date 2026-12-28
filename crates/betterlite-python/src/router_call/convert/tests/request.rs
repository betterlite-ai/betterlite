#[test]
fn request_text_must_be_a_json_object() {
    let map = object_text(r#"{"a": 1}"#, "request", "a JSON object").unwrap();
    assert_eq!(map.get("a"), Some(&number(1)));
    let error = object_text("{", "request", "a JSON object").unwrap_err();
    if let ConvertError::Json { .. } = error {
        return;
    }
    panic!("the malformed text is not a JSON error");
}

#[test]
fn request_map_refuses_non_objects() {
    let error = object_text("[1]", "request", "a JSON object").unwrap_err();
    let ConvertError::Field { field, expected } = error else {
        panic!("the error is not a field error");
    };
    assert_eq!(field, "request");
    assert_eq!(expected, "a JSON object");
}

#[test]
fn request_absent_and_null_fields_take_the_default() {
    let fields = object(
        r#"{
            "text": null,
            "flag": null,
            "ratio": null,
            "items": null,
            "nested": null
        }"#,
    );
    assert_eq!(field::<TextValue>(&fields, "text").unwrap(), None);
    assert_eq!(field::<BooleanValue>(&fields, "flag").unwrap(), None);
    assert_eq!(field::<NumberValue>(&fields, "ratio").unwrap(), None);
    assert_eq!(field::<ListValue>(&fields, "items").unwrap(), None);
    assert_eq!(field::<ObjectValue>(&fields, "nested").unwrap(), None);
    assert_eq!(field::<TextValue>(&fields, "absent").unwrap(), None);
    assert_eq!(field::<BooleanValue>(&fields, "absent").unwrap(), None);
    assert_eq!(field::<NumberValue>(&fields, "absent").unwrap(), None);
    assert_eq!(field::<ListValue>(&fields, "absent").unwrap(), None);
    assert_eq!(field::<ObjectValue>(&fields, "absent").unwrap(), None);
}

#[test]
fn request_text_field_reads_text_and_refuses_other_types() {
    let fields = object(r#"{"text": "hi"}"#);
    assert_eq!(
        field::<TextValue>(&fields, "text").unwrap(),
        Some(String::from("hi"))
    );
    assert_request_field(
        field::<TextValue>(&object(r#"{"text": true}"#), "text"),
        "text",
        "a string",
    );
    assert_request_field(
        field::<TextValue>(&object(r#"{"text": 1}"#), "text"),
        "text",
        "a string",
    );
    assert_request_field(
        field::<TextValue>(&object(r#"{"text": []}"#), "text"),
        "text",
        "a string",
    );
    assert_request_field(
        field::<TextValue>(&object(r#"{"text": {}}"#), "text"),
        "text",
        "a string",
    );
}

#[test]
fn request_boolean_field_reads_flags_and_refuses_other_types() {
    assert_eq!(
        field::<BooleanValue>(&object(r#"{"flag": true}"#), "flag").unwrap(),
        Some(true)
    );
    assert_eq!(
        field::<BooleanValue>(&object(r#"{"flag": false}"#), "flag").unwrap(),
        Some(false)
    );
    assert_request_field(
        field::<BooleanValue>(&object(r#"{"flag": 1}"#), "flag"),
        "flag",
        "a boolean",
    );
    assert_request_field(
        field::<BooleanValue>(&object(r#"{"flag": "true"}"#), "flag"),
        "flag",
        "a boolean",
    );
    assert_request_field(
        field::<BooleanValue>(&object(r#"{"flag": []}"#), "flag"),
        "flag",
        "a boolean",
    );
    assert_request_field(
        field::<BooleanValue>(&object(r#"{"flag": {}}"#), "flag"),
        "flag",
        "a boolean",
    );
}

#[test]
fn request_number_fields_check_types() {
    assert_eq!(
        field::<NumberValue>(&object(r#"{"ratio": 3}"#), "ratio").unwrap(),
        Some(3.0_f64)
    );
    assert_eq!(
        field::<NumberValue>(&object(r#"{"ratio": 2.5}"#), "ratio").unwrap(),
        Some(2.5_f64)
    );
    assert_request_field(
        field::<NumberValue>(&object(r#"{"ratio": "3"}"#), "ratio"),
        "ratio",
        "a number",
    );
    assert_request_field(
        field::<NumberValue>(&object(r#"{"ratio": true}"#), "ratio"),
        "ratio",
        "a number",
    );
    assert_request_field(
        field::<NumberValue>(&object(r#"{"ratio": []}"#), "ratio"),
        "ratio",
        "a number",
    );
    assert_request_field(
        field::<NumberValue>(&object(r#"{"ratio": {}}"#), "ratio"),
        "ratio",
        "a number",
    );
}

#[test]
fn request_list_and_object_fields_round_trip() {
    let fields = object(r#"{"items": [1, "two"], "nested": {"a": false}}"#);
    assert_eq!(
        field::<ListValue>(&fields, "items").unwrap(),
        Some(vec![number(1), Json::Text(String::from("two"))])
    );
    assert_eq!(
        field::<ObjectValue>(&fields, "nested").unwrap(),
        Some(object(r#"{"a": false}"#))
    );
}

#[rstest]
#[case::numbers(r#"{"items":1,"nested":1}"#)]
#[case::strings(r#"{"items":"x","nested":"x"}"#)]
#[case::booleans(r#"{"items":true,"nested":true}"#)]
#[case::swapped_containers(r#"{"items":{},"nested":[]}"#)]
fn request_rejects_mistyped_collections(#[case] text: &str) {
    let input = object(text);
    assert_request_field(field::<ListValue>(&input, "items"), "items", "a list");
    assert_request_field(
        field::<ObjectValue>(&input, "nested"),
        "nested",
        "a JSON object",
    );
}

#[test]
fn request_generic_request_reads_call_type_and_args() {
    let call =
        generic_request(r#"{"call_type": "anthropic_messages", "args": {"model": "g"}}"#).unwrap();
    assert_eq!(call.call_type, "anthropic_messages");
    assert_eq!(call.args.get("model"), Some(&Json::Text(String::from("g"))));
    let default = generic_request(r#"{"call_type": "anthropic_messages"}"#).unwrap();
    assert!(default.args.is_empty());
    let null_args =
        generic_request(r#"{"call_type": "anthropic_messages", "args": null}"#).unwrap();
    assert!(null_args.args.is_empty());
    assert_eq!(
        generic_field_error(r#"{"args": {}}"#),
        ("call_type", "a string")
    );
    assert_eq!(
        generic_field_error(r#"{"call_type": null}"#),
        ("call_type", "a string")
    );
    assert_eq!(
        generic_field_error(r#"{"call_type": 1}"#),
        ("call_type", "a string")
    );
    assert_eq!(
        generic_field_error(r#"{"call_type": "x", "args": []}"#),
        ("args", "a JSON object")
    );
}

#[test]
fn request_batch_answer_keeps_order_and_errors() {
    let answers = [
        Ok(AsyncAnswer::Response(Box::new(json(
            r#"{"id": "first", "_hidden_params": {"api_base": "https://a"}}"#,
        )))),
        Err(RouterError::from(plain_error("boom"))),
        Ok(AsyncAnswer::Response(Box::new(json(r#"{"id": "second"}"#)))),
        Ok(AsyncAnswer::Stream(Box::new(EmptyStream { closed: false }))),
    ];
    let text = batch_answer(&answers).unwrap();
    let Json::List(items) = json(&text) else {
        panic!("the batch answer is not a list: {text}");
    };
    assert_eq!(items.len(), 4);
    assert_eq!(
        items[0],
        json(r#"{"id": "first", "_hidden_params": {"api_base": "https://a"}}"#)
    );
    let failure = object_of(&items[1]);
    assert_eq!(failure.get("error"), Some(&Json::Bool(true)));
    assert_eq!(
        failure.get("type"),
        Some(&Json::Text(String::from("Exception")))
    );
    assert_eq!(
        failure.get("message"),
        Some(&Json::Text(String::from("boom")))
    );
    assert_eq!(items[2], json(r#"{"id": "second"}"#));
    let stream = object_of(&items[3]);
    assert_eq!(stream.get("error"), Some(&Json::Bool(true)));
    assert_eq!(
        stream.get("type"),
        Some(&Json::Text(String::from("ValueError")))
    );
    assert_eq!(
        stream.get("message"),
        Some(&Json::Text(String::from(
            "a batch item cannot answer with a stream"
        )))
    );
}

#[test]
fn request_batch_answer_keeps_router_error_fields() {
    let mut error = RouterError::from(rate_limited());
    error.num_retries = Some(2_i64);
    let text = batch_answer(&[Err(error)]).unwrap();
    let Json::List(items) = json(&text) else {
        panic!("the batch answer is not a list");
    };
    let failure = object_of(&items[0]);
    assert_eq!(failure.get("error"), Some(&Json::Bool(true)));
    assert_eq!(
        failure.get("type"),
        Some(&Json::Text(String::from("RateLimitError")))
    );
    assert_eq!(failure.get("status_code"), Some(&number(429)));
    assert_eq!(
        failure.get("llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
    assert_eq!(
        failure.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(failure.get("num_retries"), Some(&number(2)));
    assert_eq!(failure.get("max_retries"), Some(&number(2)));
}

const VIDEO_OPERATIONS: [&str; 9] = [
    "generation",
    "list",
    "status",
    "content",
    "remix",
    "create_character",
    "get_character",
    "edit",
    "extension",
];

#[tokio::test]
async fn request_video_executors_share_the_guarded_endpoint_registry() {
    let (assembled, _caches) = callback_assembly();
    let entries = &assembled.endpoints.entries;
    let names = |prefix: &'static str| {
        entries
            .iter()
            .filter_map(move |(name, _)| name.strip_prefix(prefix))
    };
    assert!(names("avideo_").eq(VIDEO_OPERATIONS));
    assert!(names("video_").eq(VIDEO_OPERATIONS));

    let (_, status) = entries
        .iter()
        .find(|(name, _)| name == "avideo_status")
        .unwrap();
    let mut request = generic_request(r#"{"call_type":"avideo_status"}"#).unwrap();
    request.args.insert(
        "api_base".to_owned(),
        Json::Text("https://unconfigured.invalid".to_owned()),
    );
    let Err(failure) = status.call(request).await else {
        panic!("video status accepted an unconfigured destination");
    };
    assert!(failure.to_string().contains("configured destination"));

    let missing_id = generic_request(r#"{"call_type":"avideo_status"}"#).unwrap();
    let Err(error) = status.call(missing_id).await else {
        panic!("video status accepted a missing video id");
    };
    assert_eq!(
        error.to_string(),
        "missing or invalid video argument 'video_id'"
    );
}

const MOCK_MESSAGES_REQUEST: &str = r#"{
    "request": {
        "model": "anthropic/claude-sonnet-4-5",
        "messages": [{"role":"user","content":"hi"}],
        "max_tokens": 12,
        "api_base": "https://example.test"
    },
    "forwarded": {
        "mock_response": "test answer",
        "litellm_metadata": {"model_info":{"id":"primary"}}
    }
}"#;

#[tokio::test]
async fn request_executors_dispatch_messages_with_deployment_metadata() {
    let environment = BTreeMap::new();
    let client = outbound_client(&environment).unwrap();
    let executors = generic_executors(&client, &[], &environment).unwrap();
    let names = executors
        .additional
        .iter()
        .map(|(name, _)| name.strip_prefix("avideo_"));
    assert!(names.eq(VIDEO_OPERATIONS.map(Some)));
    let input = serde_json::from_str(MOCK_MESSAGES_REQUEST).unwrap();
    let answer = executors.messages.dispatch(input).await.unwrap();
    let hidden = answer.source.hidden_params();
    let MessagesNativeCallResult::Native(entry) = answer.result else {
        panic!("the mock did not return a native answer");
    };
    let MessagesEntryResult::Response(body) = *entry else {
        panic!("the mock did not return a response");
    };
    assert_eq!(
        object_of(&body).get("_hidden_params"),
        Some(&Json::Object(hidden.clone()))
    );
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text(String::from("https://example.test")))
    );
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text(String::from("primary")))
    );
    assert_eq!(
        answer.source.model().as_deref(),
        Some("anthropic/claude-sonnet-4-5")
    );
}
