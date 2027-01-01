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
fn endpoint_vector_create_mock_response() {
    let created = dispatch(
        "vector_store_create",
        arguments(
            r#"{"name":"docs","custom_llm_provider":"bogus","mock_response":{"id":"vs-mock","object":"vector_store"}}"#,
        ),
    )
    .unwrap();
    let GenericOutcome::Json(Json::Object(fields)) = created else {
        panic!("expected create mock")
    };
    assert_eq!(fields.get("id"), Some(&Json::Text("vs-mock".to_owned())));
}

#[test]
fn endpoint_vector_search_mock_response() {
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
}

#[test]
fn endpoint_vector_search_sample_response() {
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
}

#[rstest]
#[case::search_empty_list(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees","mock_response":[]}"#,
    r#"{"data":[]}"#,
    r#"{"data":[]}"#
)]
#[case::search_empty_text(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees","mock_response":""}"#,
    r#"{"data":[]}"#,
    r#"{"data":[]}"#
)]
#[case::create_empty_object(
    "vector_store_create",
    r#"{"name":"docs","mock_response":{}}"#,
    r#"{"ok":true}"#,
    r#"{"ok":true}"#
)]
#[case::create_text(
    "vector_store_create",
    r#"{"name":"docs","mock_response":"anything"}"#,
    r#"{"ok":true}"#,
    r#"{"ok":true}"#
)]
fn endpoint_vector_mock_passthrough(
    #[case] name: &str,
    #[case] args: &str,
    #[case] response: &str,
    #[case] expected: &str,
) {
    let (outcome, _line, _head, _body) = call_server(name, arguments(args), response);
    let GenericOutcome::Json(Json::Object(fields)) = outcome.unwrap() else {
        panic!("expected an HTTP vector response")
    };
    assert_eq!(fields, arguments(expected));
}

#[rstest]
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

#[rstest]
#[case::create(
    "acreate_batch",
    r#"{"model":"openai/gpt-4o","input_file_id":"file-1","endpoint":"/v1/chat/completions","completion_window":"24h"}"#,
    "POST /v1/batches "
)]
#[case::retrieve(
    "aretrieve_batch",
    r#"{"batch_id":"batch-1"}"#,
    "GET /v1/batches/batch-1 "
)]
fn endpoint_batch_provider_error(#[case] name: &str, #[case] args: &str, #[case] path: &str) {
    let response =
        r#"{"error":{"message":"rejected","type":"bad_input","param":"input","code":"denied"}}"#;
    let (result, line, _body) = resource(name, args, response, "400 Bad Request");
    let Err(error) = result else {
        panic!("expected a provider error")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert!(line.starts_with(path), "{line}");
    assert_eq!(payload.kind, "BadRequestError");
    assert_eq!(payload.status_code, Some(400));
    let Some(Json::Object(fields)) = payload.body else {
        panic!("expected provider error fields")
    };
    let expected = arguments(r#"{"type":"bad_input","param":"input","code":"denied"}"#);
    assert_eq!(fields.get("type"), expected.get("type"));
    assert_eq!(fields.get("param"), expected.get("param"));
    assert_eq!(fields.get("code"), expected.get("code"));
}

fn video_generation_args() -> (RequestMap, String) {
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
    (args, encoded)
}

#[rstest]
#[case::query("line", "POST /v1/videos?trace=1 ")]
#[case::multipart("head", "multipart/form-data")]
#[case::authorization_override("head", "authorization: Bearer override")]
#[case::authorization_strips_default("head_absent", "sk-test")]
#[case::trace_header("head", "x-trace: t1")]
#[case::prompt("body", "cat")]
#[case::seconds("body", "name=\"seconds\"")]
#[case::size("body", "1280x720")]
#[case::user("body", "name=\"user\"")]
fn endpoint_video_generation_options(#[case] location: &str, #[case] expected: &str) {
    let (args, _encoded) = video_generation_args();
    let (_result, line, head, body) = call_server(
        "avideo_generation",
        args,
        r#"{"id":"vid-1","object":"video","status":"queued","seconds":"4"}"#,
    );
    let matched = match location {
        "line" => line.starts_with(expected),
        "head" => head.contains(expected),
        "body" => body.contains(expected),
        "head_absent" => !head.contains(expected),
        _ => panic!("unknown location"),
    };
    assert!(matched, "{location}: {expected}");
}

#[test]
fn endpoint_video_generation_parts() {
    let (args, encoded) = video_generation_args();
    let (_result, _line, _head, body) = call_server(
        "avideo_generation",
        args,
        r#"{"id":"vid-1","object":"video","status":"queued","seconds":"4"}"#,
    );
    assert!(body.contains("custom"), "{body}");
    assert!(body.contains("value"), "{body}");
    assert!(body.contains("char_1"), "{body}");
    assert!(!body.contains(encoded.as_str()), "{body}");
    assert!(body.contains("ref.png"), "{body}");
    assert!(body.contains("image/png"), "{body}");
    assert!(body.contains("hello"), "{body}");
    assert!(!body.contains("private"), "{body}");
    assert!(!body.contains("extra-private"), "{body}");
}

#[test]
fn endpoint_video_generation_response() {
    let (args, _encoded) = video_generation_args();
    let (result, _line, _head, _body) = call_server(
        "avideo_generation",
        args,
        r#"{"id":"vid-1","object":"video","status":"queued","seconds":"4"}"#,
    );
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
fn endpoint_video_generation_extra_body_skips_null() {
    let (result, line, _head, body) = call_server(
        "avideo_generation",
        arguments(
            r#"{"model":"openai/sora-2","prompt":"cat","seconds":"8","extra_body":{"seconds":null,"custom":null,"kept":"value"}}"#,
        ),
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    );
    assert!(line.starts_with("POST /v1/videos "), "{line}");
    assert!(body.contains("name=\"seconds\"\r\n\r\n8\r\n"), "{body}");
    assert!(body.contains("name=\"kept\"\r\n\r\nvalue\r\n"), "{body}");
    assert!(!body.contains("custom"), "{body}");
    assert!(!body.contains("null"), "{body}");
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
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
fn endpoint_video_character_get() {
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
}

#[test]
fn endpoint_video_character_create() {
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

#[rstest]
#[case::generation(
    "avideo_generation",
    r#"{"model":"openai/sora-2","prompt":"cat","custom_llm_provider":"bogus","mock_response":{"id":"vid-mock","object":"video","status":"completed"}}"#,
    "vid-mock",
    None
)]
#[case::status_text(
    "video_status",
    r#"{"video_id":"vid-1","mock_response":"{\"id\":\"vid-text\",\"object\":\"video\",\"status\":\"queued\"}"}"#,
    "vid-text",
    None
)]
#[case::character(
    "video_get_character",
    r#"{"character_id":"char-1","mock_response":{"id":"char-mock","name":"hero","created_at":1}}"#,
    "char-mock",
    Some("character")
)]
fn endpoint_video_mock_responses(
    #[case] call: &str,
    #[case] args: &str,
    #[case] expected_id: &str,
    #[case] expected_object: Option<&str>,
) {
    let outcome = dispatch(call, arguments(args)).unwrap();
    let GenericOutcome::Json(Json::Object(mocked)) = outcome else {
        panic!("expected mock video object");
    };
    assert_eq!(
        mocked.get("id"),
        Some(&Json::Text(expected_id.to_owned())),
        "{call}"
    );
    if let Some(object) = expected_object {
        assert_eq!(
            mocked.get("object"),
            Some(&Json::Text(object.to_owned())),
            "{call}"
        );
    }
}

#[test]
fn endpoint_video_mock_list() {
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
}

#[test]
fn endpoint_video_mock_content() {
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
}

#[test]
fn endpoint_video_mock_invalid_response() {
    let invalid = error_info(
        "avideo_generation",
        arguments(r#"{"prompt":"cat","mock_response":{"status":"queued"}}"#),
    );
    assert!(invalid.0.contains("id"), "{}", invalid.0);
}

#[rstest]
#[case::generation(
    "avideo_generation",
    r#"{"prompt":"cat","bogus":true,"api_key":"sk-test","api_base":"http://127.0.0.1:1/v1"}"#,
    "bogus"
)]
#[case::list("avideo_list", r#"{"bogus":true}"#, "bogus")]
#[case::status("avideo_status", r#"{"video_id":"vid-1","bogus":true}"#, "bogus")]
#[case::content("avideo_content", r#"{"video_id":"vid-1","bogus":true}"#, "bogus")]
#[case::remix(
    "video_remix",
    r#"{"video_id":"vid-1","prompt":"cat","bogus":true}"#,
    "bogus"
)]
#[case::create_character(
    "avideo_create_character",
    r#"{"name":"hero","video":"clip.mp4","bogus":true}"#,
    "bogus"
)]
#[case::get_character(
    "video_get_character",
    r#"{"character_id":"char-1","bogus":true}"#,
    "bogus"
)]
#[case::edit(
    "avideo_edit",
    r#"{"video_id":"vid-1","prompt":"cat","bogus":true}"#,
    "bogus"
)]
#[case::extension(
    "video_extension",
    r#"{"video_id":"vid-1","prompt":"cat","seconds":"4","bogus":true}"#,
    "bogus"
)]
fn endpoint_video_rejects_unknown_arguments(
    #[case] name: &str,
    #[case] text: &str,
    #[case] key: &str,
) {
    let (message, _status) = error_info(name, arguments(text));
    assert!(message.contains(key), "{name}: {message}");
}

#[rstest]
#[case::prompt_bool("avideo_generation", r#"{"prompt":true}"#, "prompt")]
#[case::seconds_number("avideo_generation", r#"{"prompt":"cat","seconds":4}"#, "seconds")]
#[case::limit_text("avideo_list", r#"{"limit":"two"}"#, "limit")]
#[case::video_id_bool("avideo_status", r#"{"video_id":true}"#, "video_id")]
#[case::variant_number("avideo_content", r#"{"video_id":"vid-1","variant":3}"#, "variant")]
#[case::remix_prompt_bool("video_remix", r#"{"video_id":"vid-1","prompt":true}"#, "prompt")]
#[case::character_name_bool(
    "avideo_create_character",
    r#"{"name":true,"video":"clip.mp4"}"#,
    "name"
)]
#[case::character_missing_video("avideo_create_character", r#"{"name":"hero"}"#, "video")]
#[case::character_id_null("video_get_character", r#"{"character_id":null}"#, "character_id")]
#[case::edit_prompt_bool("avideo_edit", r#"{"video_id":"vid-1","prompt":true}"#, "prompt")]
#[case::extension_seconds_number(
    "video_extension",
    r#"{"video_id":"vid-1","prompt":"cat","seconds":4}"#,
    "seconds"
)]
#[case::provider_number(
    "avideo_generation",
    r#"{"prompt":"cat","custom_llm_provider":5}"#,
    "custom_llm_provider"
)]
#[case::headers_number(
    "avideo_generation",
    r#"{"prompt":"cat","extra_headers":{"X":1}}"#,
    "extra_headers"
)]
#[case::query_text(
    "avideo_generation",
    r#"{"prompt":"cat","extra_query":"no"}"#,
    "extra_query"
)]
#[case::body_text(
    "avideo_generation",
    r#"{"prompt":"cat","extra_body":"no"}"#,
    "extra_body"
)]
#[case::model_number("avideo_generation", r#"{"model":5,"prompt":"cat"}"#, "model")]
#[case::list_after_number("avideo_list", r#"{"after":5}"#, "after")]
#[case::list_order_number("avideo_list", r#"{"order":5}"#, "order")]
#[case::list_user_number("avideo_list", r#"{"user":5}"#, "user")]
#[case::remix_user_number(
    "video_remix",
    r#"{"video_id":"vid-1","prompt":"cat","user":5}"#,
    "user"
)]
fn endpoint_video_rejects_bad_arguments(#[case] name: &str, #[case] text: &str, #[case] key: &str) {
    let (message, _status) = error_info(name, arguments(text));
    assert!(message.contains(key), "{name}: {message}");
}

#[rstest]
#[case::invalid_provider(
    "avideo_generation",
    r#"{"model":"sora-2","prompt":"cat","custom_llm_provider":"bogus"}"#,
    "'bogus' is not a valid LlmProviders"
)]
#[case::unsupported_generation(
    "avideo_generation",
    r#"{"model":"openai/sora-2","prompt":"cat","custom_llm_provider":"anthropic"}"#,
    "video generation is not supported for anthropic"
)]
#[case::invalid_list_provider(
    "video_list",
    r#"{"custom_llm_provider":"bogus"}"#,
    "\"bogus\" is not a provider betterlite knows"
)]
#[case::unsupported_list(
    "video_list",
    r#"{"custom_llm_provider":"anthropic"}"#,
    "video list is not supported for anthropic"
)]
#[case::gemini_generation(
    "avideo_generation",
    r#"{"model":"gemini/veo","prompt":"cat"}"#,
    "no video config is installed for 'gemini'"
)]
#[case::gemini_list(
    "video_list",
    r#"{"custom_llm_provider":"gemini"}"#,
    "no video config is installed for 'gemini'"
)]
#[case::edenai_generation(
    "avideo_generation",
    r#"{"prompt":"cat","custom_llm_provider":"edenai"}"#,
    "no video config is installed for 'edenai'"
)]
fn endpoint_video_provider_errors(#[case] name: &str, #[case] text: &str, #[case] expected: &str) {
    let (message, status) = error_info(name, arguments(text));
    assert_eq!(status, Some(400), "{name}: {message}");
    assert!(message.contains(expected), "{name}: {message}");
}

#[rstest]
#[case::status_anthropic(
    "avideo_status",
    "anthropic",
    "video status is not supported for anthropic"
)]
#[case::status_gemini("avideo_status", "gemini", "video status is not supported for gemini")]
#[case::content_anthropic(
    "avideo_content",
    "anthropic",
    "video support download is not supported for anthropic"
)]
#[case::remix_anthropic(
    "video_remix",
    "anthropic",
    "video remix is not supported for anthropic"
)]
#[case::remix_gemini("video_remix", "gemini", "no video config is installed for 'gemini'")]
#[case::edit_anthropic(
    "avideo_edit",
    "anthropic",
    "video edit is not supported for anthropic"
)]
#[case::extension_anthropic(
    "video_extension",
    "anthropic",
    "video extension is not supported for anthropic"
)]
#[case::create_character_anthropic(
    "avideo_create_character",
    "anthropic",
    "video create character is not supported for anthropic"
)]
#[case::get_character_anthropic(
    "video_get_character",
    "anthropic",
    "video get character is not supported for anthropic"
)]
fn endpoint_video_operation_provider_errors(
    #[case] name: &str,
    #[case] provider: &str,
    #[case] expected: &str,
) {
    let video_id = encode_video_id_with_provider("vid-1", provider, None);
    let args = match name {
        "avideo_status" | "avideo_content" => {
            RequestMap::from([("video_id".to_owned(), Json::Text(video_id))])
        }
        "video_remix" | "avideo_edit" => RequestMap::from([
            ("video_id".to_owned(), Json::Text(video_id)),
            ("prompt".to_owned(), Json::Text("cat".to_owned())),
        ]),
        "video_extension" => RequestMap::from([
            ("video_id".to_owned(), Json::Text(video_id)),
            ("prompt".to_owned(), Json::Text("cat".to_owned())),
            ("seconds".to_owned(), Json::Text("4".to_owned())),
        ]),
        "avideo_create_character" => arguments(&format!(
            r#"{{"name":"hero","video":"clip.mp4","custom_llm_provider":"{provider}"}}"#
        )),
        _ => arguments(&format!(
            r#"{{"character_id":"char-1","custom_llm_provider":"{provider}"}}"#
        )),
    };
    let (message, status) = error_info(name, args);
    assert_eq!(status, Some(400), "{name}: {message}");
    assert!(message.contains(expected), "{name}: {message}");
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
