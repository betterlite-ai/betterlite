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
            "count": null,
            "ratio": null,
            "items": null,
            "nested": null
        }"#,
    );
    assert_eq!(field::<TextValue>(&fields, "text").unwrap(), None);
    assert_eq!(field::<BooleanValue>(&fields, "flag").unwrap(), None);
    assert_eq!(field::<IntegerValue>(&fields, "count").unwrap(), None);
    assert_eq!(field::<NumberValue>(&fields, "ratio").unwrap(), None);
    assert_eq!(field::<ListValue>(&fields, "items").unwrap(), None);
    assert_eq!(field::<ObjectValue>(&fields, "nested").unwrap(), None);
    assert_eq!(field::<TextValue>(&fields, "absent").unwrap(), None);
    assert_eq!(field::<BooleanValue>(&fields, "absent").unwrap(), None);
    assert_eq!(field::<IntegerValue>(&fields, "absent").unwrap(), None);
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
fn request_integer_and_number_fields_check_types() {
    assert_eq!(
        field::<IntegerValue>(&object(r#"{"count": 3}"#), "count").unwrap(),
        Some(3_i64)
    );
    assert_eq!(
        field::<NumberValue>(&object(r#"{"ratio": 3}"#), "ratio").unwrap(),
        Some(3.0_f64)
    );
    assert_eq!(
        field::<NumberValue>(&object(r#"{"ratio": 2.5}"#), "ratio").unwrap(),
        Some(2.5_f64)
    );
    assert_request_field(
        field::<IntegerValue>(&object(r#"{"count": 1.5}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        field::<IntegerValue>(&object(r#"{"count": "3"}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        field::<IntegerValue>(&object(r#"{"count": true}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        field::<IntegerValue>(&object(r#"{"count": []}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        field::<IntegerValue>(&object(r#"{"count": {}}"#), "count"),
        "count",
        "an integer",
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
    assert_request_field(
        field::<ListValue>(&object(r#"{"items": 1}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        field::<ListValue>(&object(r#"{"items": "x"}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        field::<ListValue>(&object(r#"{"items": true}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        field::<ListValue>(&object(r#"{"items": {}}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        field::<ObjectValue>(&object(r#"{"nested": 1}"#), "nested"),
        "nested",
        "a JSON object",
    );
    assert_request_field(
        field::<ObjectValue>(&object(r#"{"nested": "x"}"#), "nested"),
        "nested",
        "a JSON object",
    );
    assert_request_field(
        field::<ObjectValue>(&object(r#"{"nested": true}"#), "nested"),
        "nested",
        "a JSON object",
    );
    assert_request_field(
        field::<ObjectValue>(&object(r#"{"nested": []}"#), "nested"),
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

#[tokio::test]
async fn request_executors_dispatch_messages_with_deployment_metadata() {
    let environment = BTreeMap::new();
    let client = outbound_client(&environment).unwrap();
    let executors = generic_executors(&client).unwrap();
    assert!(executors.additional.is_empty());
    let input = serde_json::from_str(
        r#"{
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
        }"#,
    )
    .unwrap();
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
