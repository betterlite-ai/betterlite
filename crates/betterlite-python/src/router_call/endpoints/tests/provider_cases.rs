use betterlite_openai::openai_video_identifiers::ids::{
    decode_video_id_with_provider, encode_character_id, encode_video_id_with_provider,
};

fn arguments(text: &str) -> RequestMap {
    serde_json::from_str(text).unwrap()
}

fn error_info(name: &str, args: RequestMap) -> (String, Option<u16>) {
    let error = failure(name, args);
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    (payload.message, payload.status_code)
}

fn call_server(
    name: &str,
    mut args: RequestMap,
    response: &str,
) -> (Result<GenericOutcome, GenericError>, String, String, String) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], response),
        Duration::ZERO,
    )
    .unwrap();
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let result = dispatch(name, args);
    let request = server.finish().unwrap();
    (result, request.line, request.head, request.body)
}

#[test]
fn endpoint_vector_create_options() {
    let (result, line, head, body) = call_server(
        "vector_store_create",
        arguments(
            r#"{"name":"docs","file_ids":["file-1"],"metadata":{"env":"test"},"extra_headers":{"X-Trace":"trace-1"},"extra_query":{"beta":5}}"#,
        ),
        r#"{"id":"vs-1","name":"docs"}"#,
    );
    assert!(line.starts_with("POST /v1/vector_stores?beta=5 "), "{line}");
    assert!(head.contains("authorization: Bearer sk-test"), "{head}");
    assert!(head.contains("x-trace: trace-1"), "{head}");
    assert!(body.contains("\"name\":\"docs\""), "{body}");
    assert!(body.contains("\"file-1\""), "{body}");
    assert!(body.contains("\"env\":\"test\""), "{body}");
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(fields))
            if fields.get("id") == Some(&Json::Text("vs-1".to_owned()))
    ));
}

#[test]
fn endpoint_vector_search_options() {
    let (result, line, head, body) = call_server(
        "avector_store_search",
        arguments(
            r#"{"vector_store_id":"vs-1","query":"trees","max_num_results":2,"filters":{"type":"eq"},"custom_llm_provider":"openai","extra_headers":{"X-Trace":"t2","Authorization":"Bearer override"},"extra_query":{"beta":"2"},"extra_body":{"ignored":"x"}}"#,
        ),
        r#"{"data":[]}"#,
    );
    assert!(
        line.starts_with("POST /v1/vector_stores/vs-1/search?beta=2 "),
        "{line}"
    );
    assert!(head.contains("authorization: Bearer override"), "{head}");
    assert!(!head.contains("sk-test"), "{head}");
    assert!(head.contains("x-trace: t2"), "{head}");
    assert!(body.contains("\"trees\""), "{body}");
    assert!(body.contains("\"max_num_results\":2"), "{body}");
    assert!(body.contains("\"type\":\"eq\""), "{body}");
    assert!(!body.contains("ignored"), "{body}");
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[test]
fn endpoint_vector_rejects_unknown_argument() {
    let create = failure(
        "vector_store_create",
        arguments(r#"{"name":"docs","bogus":true}"#),
    );
    let payload = super::NativeErrorPayload::from_generic_error(&create);
    assert!(payload.message.contains("bogus"), "{}", payload.message);
    let search = failure(
        "avector_store_search",
        arguments(r#"{"vector_store_id":"vs-1","query":"trees","bogus":true}"#),
    );
    let search_payload = super::NativeErrorPayload::from_generic_error(&search);
    assert!(
        search_payload.message.contains("bogus"),
        "{}",
        search_payload.message
    );
    let headers = error_info(
        "avector_store_search",
        arguments(r#"{"vector_store_id":"vs-1","query":"trees","extra_headers":{"X":1}}"#),
    );
    assert!(headers.0.contains("extra_headers"), "{}", headers.0);
    let query = error_info(
        "avector_store_search",
        arguments(r#"{"vector_store_id":"vs-1","query":"trees","extra_query":"no"}"#),
    );
    assert!(query.0.contains("extra_query"), "{}", query.0);
    let provider = error_info(
        "avector_store_create",
        arguments(r#"{"name":"docs","custom_llm_provider":5}"#),
    );
    assert!(provider.0.contains("custom_llm_provider"), "{}", provider.0);
}

#[test]
fn endpoint_vector_provider_errors() {
    let invalid = error_info(
        "vector_store_create",
        arguments(r#"{"name":"docs","custom_llm_provider":"bogus"}"#),
    );
    assert!(
        invalid.0.contains("bogus is not a valid LlmProviders"),
        "{}",
        invalid.0
    );
    let search = error_info(
        "avector_store_search",
        arguments(
            r#"{"vector_store_id":"vs-1","query":"trees","custom_llm_provider":"anthropic"}"#,
        ),
    );
    assert!(
        search
            .0
            .contains("Vector store search is not supported for anthropic"),
        "{}",
        search.0
    );
    let create = error_info(
        "vector_store_create",
        arguments(r#"{"name":"docs","custom_llm_provider":"gemini"}"#),
    );
    assert!(
        create
            .0
            .contains("Vector store create is not supported for gemini"),
        "{}",
        create.0
    );
}

#[test]
fn endpoint_vector_mock_responses() {
    let create = dispatch(
        "vector_store_create",
        arguments(
            r#"{"name":"docs","custom_llm_provider":"bogus","mock_response":{"id":"vs-mock","object":"vector_store"}}"#,
        ),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(created)) = create else {
        panic!("expected create mock")
    };
    assert_eq!(created.get("id"), Some(&Json::Text("vs-mock".to_owned())));
    let search = dispatch(
        "avector_store_search",
        arguments(
            r#"{"vector_store_id":"vs-1","query":"trees","custom_llm_provider":"bogus","mock_response":[{"score":0.5}]}"#,
        ),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(found)) = search else {
        panic!("expected search mock")
    };
    assert_eq!(
        found.get("object"),
        Some(&Json::Text("vector_store.search_results.page".to_owned()))
    );
    let Some(Json::List(found_items)) = found.get("data") else {
        panic!("expected search data")
    };
    assert_eq!(found_items.len(), 1_usize);
    let sample = dispatch(
        "avector_store_search",
        arguments(r#"{"vector_store_id":"vs-1","query":"trees","mock_response":"anything"}"#),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(sampled)) = sample else {
        panic!("expected sample search")
    };
    let Some(Json::List(sample_items)) = sampled.get("data") else {
        panic!("expected sample data")
    };
    assert_eq!(sample_items.len(), 1_usize);
    let (empty, _empty_line, _empty_head, _empty_body) = call_server(
        "avector_store_search",
        arguments(r#"{"vector_store_id":"vs-1","query":"trees","mock_response":[]}"#),
        r#"{"data":[]}"#,
    );
    let GenericOutcome::Json(Json::Object(empty_fields)) = empty.unwrap() else {
        panic!("expected an empty search")
    };
    assert_eq!(
        empty_fields,
        RequestMap::from([("data".to_owned(), Json::List(Vec::new()))])
    );
    let (empty_text, _text_line, _text_head, _text_body) = call_server(
        "avector_store_search",
        arguments(r#"{"vector_store_id":"vs-1","query":"trees","mock_response":""}"#),
        r#"{"data":[]}"#,
    );
    let GenericOutcome::Json(Json::Object(text_fields)) = empty_text.unwrap() else {
        panic!("expected an empty text search")
    };
    assert_eq!(
        text_fields,
        RequestMap::from([("data".to_owned(), Json::List(Vec::new()))])
    );
    let (created_http, _created_line, _created_head, _created_body) = call_server(
        "vector_store_create",
        arguments(r#"{"name":"docs","mock_response":{}}"#),
        r#"{"ok":true}"#,
    );
    let GenericOutcome::Json(Json::Object(created_fields)) = created_http.unwrap() else {
        panic!("expected an HTTP create")
    };
    assert_eq!(
        created_fields,
        RequestMap::from([("ok".to_owned(), Json::Bool(true))])
    );
    let (created_text, _create_line, _create_head, _create_body) = call_server(
        "vector_store_create",
        arguments(r#"{"name":"docs","mock_response":"anything"}"#),
        r#"{"ok":true}"#,
    );
    let GenericOutcome::Json(Json::Object(create_fields)) = created_text.unwrap() else {
        panic!("expected an HTTP text create")
    };
    assert_eq!(
        create_fields,
        RequestMap::from([("ok".to_owned(), Json::Bool(true))])
    );
}

#[rstest]
#[case::list_headers(
    "alist_batches",
    r#"{"model":"m","extra_headers":{"x":"y"}}"#,
    "extra_headers"
)]
#[case::list_body(
    "alist_batches",
    r#"{"model":"m","extra_body":{"x":"y"}}"#,
    "extra_body"
)]
#[case::list_unknown("alist_batches", r#"{"model":"m","bogus":true}"#, "bogus")]
#[case::create_unknown("acreate_batch", r#"{"model":"openai/gpt-4o","bogus":true}"#, "bogus")]
#[case::retrieve_unknown(
    "aretrieve_batch",
    r#"{"model":"openai/gpt-4o","bogus":true}"#,
    "bogus"
)]
#[case::cancel_unknown("acancel_batch", r#"{"model":"openai/gpt-4o","bogus":true}"#, "bogus")]
fn endpoint_batch_rejects_argument(#[case] name: &str, #[case] args: &str, #[case] key: &str) {
    let (message, _status) = error_info(name, arguments(args));
    assert!(message.contains(key), "{name}: {message}");
}

#[test]
fn endpoint_video_generation_options() {
    let encoded = encode_character_id("char_1", "openai", None);
    let mut args = arguments(
        r#"{"model":"openai/sora-2","prompt":"cat","seconds":"4","size":"1280x720","user":"u1","litellm_metadata":"private","extra_query":{"trace":"1"},"extra_headers":{"X-Trace":"t1","Authorization":"Bearer override"},"extra_body":{"custom":"value","litellm_metadata":"extra-private"}}"#,
    );
    args.insert(
        "characters".to_owned(),
        Json::List(vec![Json::Object(RequestMap::from([(
            "id".to_owned(),
            Json::Text(encoded.clone()),
        )]))]),
    );
    args.insert(
        "input_reference".to_owned(),
        serde_json::from_str(
            r#"{"filename":"ref.png","content_type":"image/png","data_base64":"aGVsbG8="}"#,
        )
        .unwrap(),
    );
    let (result, line, head, body) = call_server(
        "avideo_generation",
        args,
        r#"{"id":"vid-1","object":"video","status":"queued","seconds":"4"}"#,
    );
    assert!(line.starts_with("POST /v1/videos?trace=1 "), "{line}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(head.contains("authorization: Bearer override"), "{head}");
    assert!(!head.contains("sk-test"), "{head}");
    assert!(head.contains("x-trace: t1"), "{head}");
    assert!(body.contains("cat"), "{body}");
    assert!(body.contains("name=\"seconds\""), "{body}");
    assert!(body.contains("1280x720"), "{body}");
    assert!(body.contains("name=\"user\""), "{body}");
    assert!(body.contains("custom"), "{body}");
    assert!(body.contains("value"), "{body}");
    assert!(body.contains("char_1"), "{body}");
    assert!(!body.contains(encoded.as_str()), "{body}");
    assert!(body.contains("ref.png"), "{body}");
    assert!(body.contains("image/png"), "{body}");
    assert!(body.contains("hello"), "{body}");
    assert!(!body.contains("private"), "{body}");
    assert!(!body.contains("extra-private"), "{body}");
    let GenericOutcome::Json(Json::Object(response)) = result.unwrap() else {
        panic!("expected a video object")
    };
    let Some(Json::Text(id)) = response.get("id") else {
        panic!("expected wrapped video id")
    };
    let decoded = decode_video_id_with_provider(id);
    assert_eq!(decoded.video_id, "vid-1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(decoded.model_id.as_deref(), Some("sora-2"));
    assert!(matches!(response.get("usage"), Some(Json::Object(_))));
}

#[test]
fn endpoint_video_list_cursor() {
    let after = encode_video_id_with_provider("vid-0", "openai", Some("sora-2"));
    let mut args = arguments(
        r#"{"model":"openai/sora-2","limit":2,"order":"asc","user":"u1","extra_query":{"extra":"yes","limit":"5"}}"#,
    );
    args.insert("after".to_owned(), Json::Text(after));
    let (result, line, _head, _body) = call_server(
        "video_list",
        args,
        r#"{"object":"list","data":[{"id":"vid-1","object":"video","status":"queued","model":"sora-2"}],"first_id":"vid-1","last_id":"vid-2","has_more":false}"#,
    );
    assert!(line.starts_with("GET /v1/videos?"), "{line}");
    assert!(line.contains("after=vid-0"), "{line}");
    assert!(line.contains("limit=5"), "{line}");
    assert!(line.contains("order=asc"), "{line}");
    assert!(line.contains("extra=yes"), "{line}");
    let GenericOutcome::Json(Json::Object(listed)) = result.unwrap() else {
        panic!("expected a video list")
    };
    let Some(Json::List(items)) = listed.get("data") else {
        panic!("expected list data")
    };
    let Some(Json::Object(first)) = items.first() else {
        panic!("expected first item")
    };
    let Some(Json::Text(item_id)) = first.get("id") else {
        panic!("expected item id")
    };
    let decoded = decode_video_id_with_provider(item_id);
    assert_eq!(decoded.video_id, "vid-1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
    let Some(Json::Text(first_id)) = listed.get("first_id") else {
        panic!("expected first cursor")
    };
    assert_eq!(decode_video_id_with_provider(first_id).video_id, "vid-1");
    let Some(Json::Text(last_id)) = listed.get("last_id") else {
        panic!("expected last cursor")
    };
    assert_eq!(decode_video_id_with_provider(last_id).video_id, "vid-2");
}

#[test]
fn endpoint_video_status_decodes_video_id() {
    let encoded = encode_video_id_with_provider("vid-1", "anthropic", None);
    let args = RequestMap::from([
        ("video_id".to_owned(), Json::Text(encoded)),
        (
            "custom_llm_provider".to_owned(),
            Json::Text("openai".to_owned()),
        ),
        (
            "extra_query".to_owned(),
            serde_json::from_str(r#"{"q":"1"}"#).unwrap(),
        ),
    ]);
    let (result, line, _head, _body) = call_server(
        "avideo_status",
        args,
        r#"{"id":"vid-1","object":"video","status":"completed"}"#,
    );
    assert!(line.starts_with("GET /v1/videos/vid-1?q=1 "), "{line}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a video object")
    };
    let Some(Json::Text(id)) = fields.get("id") else {
        panic!("expected wrapped id")
    };
    let decoded = decode_video_id_with_provider(id);
    assert_eq!(decoded.video_id, "vid-1");
    assert_eq!(decoded.custom_llm_provider.as_deref(), Some("openai"));
}

#[test]
fn endpoint_video_remix() {
    let (result, line, head, body) = call_server(
        "video_remix",
        arguments(
            r#"{"video_id":"vid-1","prompt":"cat","user":"u1","extra_query":{"r":"1"},"extra_headers":{"X-R":"r1"},"extra_body":{"prompt":"override","extra":"x"}}"#,
        ),
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(
        line.starts_with("POST /v1/videos/vid-1/remix?r=1 "),
        "{line}"
    );
    assert!(head.contains("x-r: r1"), "{head}");
    assert!(body.contains("\"prompt\":\"override\""), "{body}");
    assert!(body.contains("\"extra\":\"x\""), "{body}");
    assert!(!body.contains("u1"), "{body}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a video object")
    };
    let Some(Json::Text(id)) = fields.get("id") else {
        panic!("expected wrapped id")
    };
    assert_eq!(decode_video_id_with_provider(id).video_id, "vid-1");
}

#[test]
fn endpoint_video_content_variant() {
    let raw = "raw-video";
    let (result, line, head, _body) = call_server(
        "avideo_content",
        arguments(
            r#"{"video_id":"vid-1","variant":"low res","extra_query":{"q":"1"},"extra_headers":{"X-C":"c"}}"#,
        ),
        raw,
    );
    assert!(
        line.starts_with("GET /v1/videos/vid-1/content?variant=low+res&q=1 "),
        "{line}"
    );
    assert!(head.contains("x-c: c"), "{head}");
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Bytes(data) if data == raw.as_bytes()
    ));
}

#[test]
fn endpoint_video_edit() {
    let (result, line, _head, body) = call_server(
        "avideo_edit",
        arguments(
            r#"{"video_id":"vid-1","prompt":"cat","extra_query":{"q":"1"},"extra_body":{"prompt":"override","video":{"id":"other"},"extra":"x"}}"#,
        ),
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(line.starts_with("POST /v1/videos/edits?q=1 "), "{line}");
    let sent: RequestMap = serde_json::from_str(&body).unwrap();
    assert_eq!(sent.get("prompt"), Some(&Json::Text("override".to_owned())));
    assert_eq!(sent.get("extra"), Some(&Json::Text("x".to_owned())));
    let Some(Json::Object(video)) = sent.get("video") else {
        panic!("expected video reference")
    };
    assert_eq!(video.get("id"), Some(&Json::Text("other".to_owned())));
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a video object")
    };
    let Some(Json::Text(id)) = fields.get("id") else {
        panic!("expected wrapped id")
    };
    assert_eq!(decode_video_id_with_provider(id).video_id, "vid-1");
}

#[test]
fn endpoint_video_edit_forms() {
    let (result, line, head, body) = call_server(
        "avideo_edit",
        arguments(
            r#"{"video_id":"vid-1","prompt":"cat","video":"clip.mp4","extra_query":{"q":"1"}}"#,
        ),
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(line.starts_with("POST /v1/videos/edits?q=1 "), "{line}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(body.contains("cat"), "{body}");
    assert!(body.contains("clip.mp4"), "{body}");
    assert!(body.contains("input_video.mp4"), "{body}");
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    let mut args = arguments(r#"{"video_id":"vid-1","prompt":"cat"}"#);
    args.insert(
        "video".to_owned(),
        serde_json::from_str(r#"{"filename":"clip.mp4","data_base64":"aGVsbG8="}"#).unwrap(),
    );
    let (uploaded, upload_line, upload_head, upload_body) = call_server(
        "avideo_edit",
        args,
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(
        upload_line.starts_with("POST /v1/videos/edits "),
        "{upload_line}"
    );
    assert!(upload_head.contains("multipart/form-data"), "{upload_head}");
    assert!(upload_body.contains("clip.mp4"), "{upload_body}");
    assert!(upload_body.contains("hello"), "{upload_body}");
    assert!(matches!(
        uploaded.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[test]
fn endpoint_video_extension() {
    let (result, line, _head, body) = call_server(
        "video_extension",
        arguments(
            r#"{"video_id":"vid-1","prompt":"cat","seconds":"4","extra_query":{"q":"1"},"extra_body":{"seconds":"8","extra":"x"}}"#,
        ),
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(
        line.starts_with("POST /v1/videos/extensions?q=1 "),
        "{line}"
    );
    let sent: RequestMap = serde_json::from_str(&body).unwrap();
    assert_eq!(sent.get("prompt"), Some(&Json::Text("cat".to_owned())));
    assert_eq!(sent.get("seconds"), Some(&Json::Text("8".to_owned())));
    assert_eq!(sent.get("extra"), Some(&Json::Text("x".to_owned())));
    let Some(Json::Object(video)) = sent.get("video") else {
        panic!("expected video reference")
    };
    assert_eq!(video.get("id"), Some(&Json::Text("vid-1".to_owned())));
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[test]
fn endpoint_video_characters() {
    let encoded = encode_character_id("char_1", "openai", None);
    let args = RequestMap::from([
        ("character_id".to_owned(), Json::Text(encoded)),
        (
            "extra_query".to_owned(),
            serde_json::from_str(r#"{"q":"1"}"#).unwrap(),
        ),
    ]);
    let (result, line, _head, _body) = call_server(
        "video_get_character",
        args,
        r#"{"id":"char-1","name":"hero","created_at":1}"#,
    );
    assert!(
        line.starts_with("GET /v1/videos/characters/char_1?q=1 "),
        "{line}"
    );
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a character")
    };
    assert_eq!(
        fields.get("object"),
        Some(&Json::Text("character".to_owned()))
    );
    let mut create = arguments(r#"{"name":"hero","extra_query":{"q":"1"}}"#);
    create.insert(
        "video".to_owned(),
        serde_json::from_str(r#"{"filename":"hero.mp4","data_base64":"aGVsbG8="}"#).unwrap(),
    );
    let (created, create_line, create_head, create_body) = call_server(
        "avideo_create_character",
        create,
        r#"{"id":"char-2","name":"hero","created_at":1}"#,
    );
    assert!(
        create_line.starts_with("POST /v1/videos/characters?q=1 "),
        "{create_line}"
    );
    assert!(create_head.contains("multipart/form-data"), "{create_head}");
    assert!(create_body.contains("hero.mp4"), "{create_body}");
    assert!(create_body.contains("hello"), "{create_body}");
    assert!(matches!(
        created.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[test]
fn endpoint_video_mock_responses() {
    let generated = dispatch(
        "avideo_generation",
        arguments(
            r#"{"model":"openai/sora-2","prompt":"cat","custom_llm_provider":"bogus","mock_response":{"id":"vid-mock","object":"video","status":"completed"}}"#,
        ),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(created)) = generated else {
        panic!("expected mock video")
    };
    assert_eq!(created.get("id"), Some(&Json::Text("vid-mock".to_owned())));
    let status = dispatch(
        "video_status",
        arguments(
            r#"{"video_id":"vid-1","mock_response":"{\"id\":\"vid-text\",\"object\":\"video\",\"status\":\"queued\"}"}"#,
        ),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(texted)) = status else {
        panic!("expected mock text video")
    };
    assert_eq!(texted.get("id"), Some(&Json::Text("vid-text".to_owned())));
    let listed = dispatch(
        "video_list",
        arguments(r#"{"mock_response":[{"id":"vid-list","object":"video","status":"queued"}]}"#),
    )
    .unwrap();
    let GenericOutcome::Json(Json::List(items)) = listed else {
        panic!("expected mock list")
    };
    assert_eq!(items.len(), 1_usize);
    let empty = dispatch("video_list", arguments(r#"{"mock_response":[]}"#)).unwrap();
    assert!(matches!(
        empty,
        GenericOutcome::Json(Json::List(empty_items)) if empty_items.is_empty()
    ));
    let character = dispatch(
        "video_get_character",
        arguments(
            r#"{"character_id":"char-1","mock_response":{"id":"char-mock","name":"hero","created_at":1}}"#,
        ),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(mocked)) = character else {
        panic!("expected mock character")
    };
    assert_eq!(mocked.get("id"), Some(&Json::Text("char-mock".to_owned())));
    assert_eq!(
        mocked.get("object"),
        Some(&Json::Text("character".to_owned()))
    );
    let raw = "raw-video";
    let (content, line, _head, _body) = call_server(
        "avideo_content",
        arguments(
            r#"{"video_id":"vid-1","mock_response":{"id":"vid-mock","object":"video","status":"completed"}}"#,
        ),
        raw,
    );
    assert!(line.starts_with("GET /v1/videos/vid-1/content "), "{line}");
    assert!(matches!(
        content.unwrap(),
        GenericOutcome::Bytes(data) if data == raw.as_bytes()
    ));
    let invalid = error_info(
        "avideo_generation",
        arguments(r#"{"prompt":"cat","mock_response":{"status":"queued"}}"#),
    );
    assert!(invalid.0.contains("id"), "{}", invalid.0);
}

#[test]
fn endpoint_video_rejects_unknown_arguments() {
    let cases = [
        (
            "avideo_generation",
            r#"{"prompt":"cat","bogus":true,"api_key":"sk-test","api_base":"http://127.0.0.1:1/v1"}"#,
            "bogus",
        ),
        ("avideo_list", r#"{"bogus":true}"#, "bogus"),
        (
            "avideo_status",
            r#"{"video_id":"vid-1","bogus":true}"#,
            "bogus",
        ),
        (
            "avideo_content",
            r#"{"video_id":"vid-1","bogus":true}"#,
            "bogus",
        ),
        (
            "video_remix",
            r#"{"video_id":"vid-1","prompt":"cat","bogus":true}"#,
            "bogus",
        ),
        (
            "avideo_create_character",
            r#"{"name":"hero","video":"clip.mp4","bogus":true}"#,
            "bogus",
        ),
        (
            "video_get_character",
            r#"{"character_id":"char-1","bogus":true}"#,
            "bogus",
        ),
        (
            "avideo_edit",
            r#"{"video_id":"vid-1","prompt":"cat","bogus":true}"#,
            "bogus",
        ),
        (
            "video_extension",
            r#"{"video_id":"vid-1","prompt":"cat","seconds":"4","bogus":true}"#,
            "bogus",
        ),
    ];
    for (name, text, key) in cases {
        let (message, _status) = error_info(name, arguments(text));
        assert!(message.contains(key), "{name}: {message}");
    }
}

#[test]
fn endpoint_video_rejects_bad_arguments() {
    let cases = [
        ("avideo_generation", r#"{"prompt":true}"#, "prompt"),
        (
            "avideo_generation",
            r#"{"prompt":"cat","seconds":4}"#,
            "seconds",
        ),
        ("avideo_list", r#"{"limit":"two"}"#, "limit"),
        ("avideo_status", r#"{"video_id":true}"#, "video_id"),
        (
            "avideo_content",
            r#"{"video_id":"vid-1","variant":3}"#,
            "variant",
        ),
        (
            "video_remix",
            r#"{"video_id":"vid-1","prompt":true}"#,
            "prompt",
        ),
        (
            "avideo_create_character",
            r#"{"name":true,"video":"clip.mp4"}"#,
            "name",
        ),
        ("avideo_create_character", r#"{"name":"hero"}"#, "video"),
        (
            "video_get_character",
            r#"{"character_id":null}"#,
            "character_id",
        ),
        (
            "avideo_edit",
            r#"{"video_id":"vid-1","prompt":true}"#,
            "prompt",
        ),
        (
            "video_extension",
            r#"{"video_id":"vid-1","prompt":"cat","seconds":4}"#,
            "seconds",
        ),
        (
            "avideo_generation",
            r#"{"prompt":"cat","custom_llm_provider":5}"#,
            "custom_llm_provider",
        ),
        (
            "avideo_generation",
            r#"{"prompt":"cat","extra_headers":{"X":1}}"#,
            "extra_headers",
        ),
        (
            "avideo_generation",
            r#"{"prompt":"cat","extra_query":"no"}"#,
            "extra_query",
        ),
        (
            "avideo_generation",
            r#"{"prompt":"cat","extra_body":"no"}"#,
            "extra_body",
        ),
        (
            "avideo_generation",
            r#"{"model":5,"prompt":"cat"}"#,
            "model",
        ),
        ("avideo_list", r#"{"after":5}"#, "after"),
        ("avideo_list", r#"{"order":5}"#, "order"),
        ("avideo_list", r#"{"user":5}"#, "user"),
        (
            "video_remix",
            r#"{"video_id":"vid-1","prompt":"cat","user":5}"#,
            "user",
        ),
    ];
    for (name, text, key) in cases {
        let (message, _status) = error_info(name, arguments(text));
        assert!(message.contains(key), "{name}: {message}");
    }
}

#[test]
fn endpoint_video_provider_errors() {
    let cases = [
        (
            "avideo_generation",
            arguments(r#"{"model":"sora-2","prompt":"cat","custom_llm_provider":"bogus"}"#),
            "'bogus' is not a valid LlmProviders",
        ),
        (
            "avideo_generation",
            arguments(
                r#"{"model":"openai/sora-2","prompt":"cat","custom_llm_provider":"anthropic"}"#,
            ),
            "video generation is not supported for anthropic",
        ),
        (
            "video_list",
            arguments(r#"{"custom_llm_provider":"bogus"}"#),
            "\"bogus\" is not a provider betterlite knows",
        ),
        (
            "video_list",
            arguments(r#"{"custom_llm_provider":"anthropic"}"#),
            "video list is not supported for anthropic",
        ),
        (
            "avideo_generation",
            arguments(r#"{"model":"gemini/veo","prompt":"cat"}"#),
            "no video config is installed for 'gemini'",
        ),
        (
            "video_list",
            arguments(r#"{"custom_llm_provider":"gemini"}"#),
            "no video config is installed for 'gemini'",
        ),
        (
            "avideo_generation",
            arguments(r#"{"prompt":"cat","custom_llm_provider":"edenai"}"#),
            "no video config is installed for 'edenai'",
        ),
    ];
    for (name, args, expected) in cases {
        let (message, status) = error_info(name, args);
        assert_eq!(status, Some(400), "{name}: {message}");
        assert!(message.contains(expected), "{name}: {message}");
    }
}

#[test]
fn endpoint_video_operation_provider_errors() {
    let missing = encode_video_id_with_provider("vid-1", "anthropic", None);
    let unsupported = encode_video_id_with_provider("vid-1", "gemini", None);
    let cases = [
        (
            "avideo_status",
            RequestMap::from([("video_id".to_owned(), Json::Text(missing.clone()))]),
            "video status is not supported for anthropic",
        ),
        (
            "avideo_status",
            RequestMap::from([("video_id".to_owned(), Json::Text(unsupported.clone()))]),
            "video status is not supported for gemini",
        ),
        (
            "avideo_content",
            RequestMap::from([("video_id".to_owned(), Json::Text(missing.clone()))]),
            "video support download is not supported for anthropic",
        ),
        (
            "video_remix",
            RequestMap::from([
                ("video_id".to_owned(), Json::Text(missing.clone())),
                ("prompt".to_owned(), Json::Text("cat".to_owned())),
            ]),
            "video remix is not supported for anthropic",
        ),
        (
            "video_remix",
            RequestMap::from([
                ("video_id".to_owned(), Json::Text(unsupported.clone())),
                ("prompt".to_owned(), Json::Text("cat".to_owned())),
            ]),
            "no video config is installed for 'gemini'",
        ),
        (
            "avideo_edit",
            RequestMap::from([
                ("video_id".to_owned(), Json::Text(missing.clone())),
                ("prompt".to_owned(), Json::Text("cat".to_owned())),
            ]),
            "video edit is not supported for anthropic",
        ),
        (
            "video_extension",
            RequestMap::from([
                ("video_id".to_owned(), Json::Text(missing.clone())),
                ("prompt".to_owned(), Json::Text("cat".to_owned())),
                ("seconds".to_owned(), Json::Text("4".to_owned())),
            ]),
            "video extension is not supported for anthropic",
        ),
        (
            "avideo_create_character",
            arguments(r#"{"name":"hero","video":"clip.mp4","custom_llm_provider":"anthropic"}"#),
            "video create character is not supported for anthropic",
        ),
        (
            "video_get_character",
            arguments(r#"{"character_id":"char-1","custom_llm_provider":"anthropic"}"#),
            "video get character is not supported for anthropic",
        ),
    ];
    for (name, args, expected) in cases {
        let (message, status) = error_info(name, args);
        assert_eq!(status, Some(400), "{name}: {message}");
        assert!(message.contains(expected), "{name}: {message}");
    }
}

#[test]
fn endpoint_video_invalid_headers() {
    let bad_name = RequestMap::from([
        ("video_id".to_owned(), Json::Text("vid-1".to_owned())),
        (
            "api_base".to_owned(),
            Json::Text("http://127.0.0.1:1/v1".to_owned()),
        ),
        ("api_key".to_owned(), Json::Text("sk-test".to_owned())),
        (
            "extra_headers".to_owned(),
            Json::Object(RequestMap::from([(
                "bad header".to_owned(),
                Json::Text("value".to_owned()),
            )])),
        ),
    ]);
    let (name_message, name_status) = error_info("avideo_status", bad_name);
    assert_eq!(name_status, Some(500), "{name_message}");
    assert!(name_message.contains("header"), "{name_message}");
    let bad_value = RequestMap::from([
        ("video_id".to_owned(), Json::Text("vid-1".to_owned())),
        (
            "api_base".to_owned(),
            Json::Text("http://127.0.0.1:1/v1".to_owned()),
        ),
        ("api_key".to_owned(), Json::Text("sk-test".to_owned())),
        (
            "extra_headers".to_owned(),
            Json::Object(RequestMap::from([(
                "X-Bad".to_owned(),
                Json::Text("bad\nvalue".to_owned()),
            )])),
        ),
    ]);
    let (value_message, value_status) = error_info("avideo_status", bad_value);
    assert_eq!(value_status, Some(500), "{value_message}");
    assert!(value_message.contains("header"), "{value_message}");
}
