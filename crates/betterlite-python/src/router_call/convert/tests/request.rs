#[test]
fn request_text_must_be_a_json_object() {
    let map = request_map(r#"{"a": 1}"#).unwrap();
    assert_eq!(map.get("a"), Some(&number(1)));
    let error = request_map("{").unwrap_err();
    if let ConvertError::Json { .. } = error {
        return;
    }
    panic!("the malformed text is not a JSON error");
}

#[test]
fn request_map_refuses_non_objects() {
    let error = request_map("[1]").unwrap_err();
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
    assert_eq!(text_field(&fields, "text").unwrap(), None);
    assert_eq!(boolean_field(&fields, "flag").unwrap(), None);
    assert_eq!(integer_field(&fields, "count").unwrap(), None);
    assert_eq!(number_field(&fields, "ratio").unwrap(), None);
    assert_eq!(list_field(&fields, "items").unwrap(), None);
    assert_eq!(object_field(&fields, "nested").unwrap(), None);
    assert_eq!(text_field(&fields, "absent").unwrap(), None);
    assert_eq!(boolean_field(&fields, "absent").unwrap(), None);
    assert_eq!(integer_field(&fields, "absent").unwrap(), None);
    assert_eq!(number_field(&fields, "absent").unwrap(), None);
    assert_eq!(list_field(&fields, "absent").unwrap(), None);
    assert_eq!(object_field(&fields, "absent").unwrap(), None);
}

#[test]
fn request_text_field_reads_text_and_refuses_other_types() {
    let fields = object(r#"{"text": "hi"}"#);
    assert_eq!(
        text_field(&fields, "text").unwrap(),
        Some(String::from("hi"))
    );
    assert_request_field(
        text_field(&object(r#"{"text": true}"#), "text"),
        "text",
        "a string",
    );
    assert_request_field(
        text_field(&object(r#"{"text": 1}"#), "text"),
        "text",
        "a string",
    );
    assert_request_field(
        text_field(&object(r#"{"text": []}"#), "text"),
        "text",
        "a string",
    );
    assert_request_field(
        text_field(&object(r#"{"text": {}}"#), "text"),
        "text",
        "a string",
    );
}

#[test]
fn request_boolean_field_reads_flags_and_refuses_other_types() {
    assert_eq!(
        boolean_field(&object(r#"{"flag": true}"#), "flag").unwrap(),
        Some(true)
    );
    assert_eq!(
        boolean_field(&object(r#"{"flag": false}"#), "flag").unwrap(),
        Some(false)
    );
    assert_request_field(
        boolean_field(&object(r#"{"flag": 1}"#), "flag"),
        "flag",
        "a boolean",
    );
    assert_request_field(
        boolean_field(&object(r#"{"flag": "true"}"#), "flag"),
        "flag",
        "a boolean",
    );
    assert_request_field(
        boolean_field(&object(r#"{"flag": []}"#), "flag"),
        "flag",
        "a boolean",
    );
    assert_request_field(
        boolean_field(&object(r#"{"flag": {}}"#), "flag"),
        "flag",
        "a boolean",
    );
}

#[test]
fn request_integer_and_number_fields_check_types() {
    assert_eq!(
        integer_field(&object(r#"{"count": 3}"#), "count").unwrap(),
        Some(3_i64)
    );
    assert_eq!(
        number_field(&object(r#"{"ratio": 3}"#), "ratio").unwrap(),
        Some(3.0_f64)
    );
    assert_eq!(
        number_field(&object(r#"{"ratio": 2.5}"#), "ratio").unwrap(),
        Some(2.5_f64)
    );
    assert_request_field(
        integer_field(&object(r#"{"count": 1.5}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        integer_field(&object(r#"{"count": "3"}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        integer_field(&object(r#"{"count": true}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        integer_field(&object(r#"{"count": []}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        integer_field(&object(r#"{"count": {}}"#), "count"),
        "count",
        "an integer",
    );
    assert_request_field(
        number_field(&object(r#"{"ratio": "3"}"#), "ratio"),
        "ratio",
        "a number",
    );
    assert_request_field(
        number_field(&object(r#"{"ratio": true}"#), "ratio"),
        "ratio",
        "a number",
    );
    assert_request_field(
        number_field(&object(r#"{"ratio": []}"#), "ratio"),
        "ratio",
        "a number",
    );
    assert_request_field(
        number_field(&object(r#"{"ratio": {}}"#), "ratio"),
        "ratio",
        "a number",
    );
}

#[test]
fn request_list_and_object_fields_round_trip() {
    let fields = object(r#"{"items": [1, "two"], "nested": {"a": false}}"#);
    assert_eq!(
        list_field(&fields, "items").unwrap(),
        Some(vec![number(1), Json::Text(String::from("two"))])
    );
    assert_eq!(
        object_field(&fields, "nested").unwrap(),
        Some(object(r#"{"a": false}"#))
    );
    assert_request_field(
        list_field(&object(r#"{"items": 1}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        list_field(&object(r#"{"items": "x"}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        list_field(&object(r#"{"items": true}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        list_field(&object(r#"{"items": {}}"#), "items"),
        "items",
        "a list",
    );
    assert_request_field(
        object_field(&object(r#"{"nested": 1}"#), "nested"),
        "nested",
        "a JSON object",
    );
    assert_request_field(
        object_field(&object(r#"{"nested": "x"}"#), "nested"),
        "nested",
        "a JSON object",
    );
    assert_request_field(
        object_field(&object(r#"{"nested": true}"#), "nested"),
        "nested",
        "a JSON object",
    );
    assert_request_field(
        object_field(&object(r#"{"nested": []}"#), "nested"),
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
fn request_encode_writes_json() {
    assert_eq!(encode(&json(r#"{"a": [1, 2]}"#)).unwrap(), r#"{"a":[1,2]}"#);
    assert_eq!(encode(&Json::Null).unwrap(), "null");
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
