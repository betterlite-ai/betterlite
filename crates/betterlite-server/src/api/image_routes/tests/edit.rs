use super::*;

#[tokio::test]
async fn image_edit_form() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("image[]", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
            ("mask[]", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
            ("model", None, "gpt-image-1"),
            ("n", None, "2"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let records = fixture.edit.records();
    let record = records.last().expect("one pre-call");
    assert_eq!(record.route, "image_edit");
    assert_eq!(record.data.get("n").and_then(JsonValue::as_i64), Some(2));
    assert_eq!(record.data.get("prompt"), Some(&JsonValue::Null));
    assert!(!record.data.contains_key("image"));
    assert!(!record.data.contains_key("image[]"));
    assert!(!record.data.contains_key("mask"));
    assert!(!record.data.contains_key("mask[]"));
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(field_text(&form, "model").as_deref(), Some("gpt-image-1"));
    assert_eq!(field_text(&form, "n").as_deref(), Some("2"));
    assert_eq!(field_text(&form, "prompt"), None);
    // every image repeats the field in order, and only the first uploaded mask reaches the provider
    assert_eq!(
        uploads_of(&form),
        [
            (
                String::from("image[]"),
                String::from("image.png"),
                b"abc".to_vec()
            ),
            (
                String::from("image[]"),
                String::from("image.png"),
                b"def".to_vec()
            ),
            (
                String::from("mask"),
                String::from("mask.png"),
                b"ghi".to_vec()
            ),
        ]
    );

    let single_request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (single_served, single_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(single_request)
    );
    let single_answered = answer(single_response.expect("the route answers")).await;
    assert_eq!(single_answered.status, 200);
    let single_form = form_of(&single_served.expect("one provider call"));
    assert_eq!(field_text(&single_form, "prompt").as_deref(), Some("paint"));
    assert_eq!(
        uploads_of(&single_form),
        [(
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec()
        )]
    );

    // a plain mask upload without the array spelling is one mask, not a conflict
    let mask_request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
            ("mask", Some("m.png"), "ghi"),
        ],
    );
    let (mask_served, mask_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(mask_request)
    );
    let mask_answered = answer(mask_response.expect("the route answers")).await;
    assert_eq!(mask_answered.status, 200);
    let mask_form = form_of(&mask_served.expect("one provider call"));
    assert_eq!(
        uploads_of(&mask_form),
        [
            (
                String::from("image[]"),
                String::from("image.png"),
                b"abc".to_vec()
            ),
            (
                String::from("mask"),
                String::from("mask.png"),
                b"ghi".to_vec()
            ),
        ]
    );

    // no route-level 422 for a missing image: litellm.aimage_edit requires one, so its own validation fails with the internal error envelope and no provider call
    let before = fixture.edit.records().len();
    let missing_request = edit_request(
        "/v1/images/edits",
        &[("model", None, "gpt-image-1"), ("prompt", None, "paint")],
    );
    let (missing_served, missing_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(missing_request)
    );
    let missing_answered = answer(missing_response.expect("the route answers")).await;
    assert_eq!(missing_answered.status, 500);
    assert_eq!(
        error_field(&missing_answered, "type"),
        "internal_server_error"
    );
    assert_eq!(error_field(&missing_answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&missing_answered, "code"), "500");
    assert_eq!(
        error_field(&missing_answered, "message"),
        "aimage_edit() missing 1 required positional argument: 'image'"
    );
    assert!(missing_served.is_none());
    assert_eq!(fixture.edit.records().len(), before + 1);
}

#[tokio::test]
async fn edit_reply_that_is_not_json_keeps_its_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, "not json")),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    // a 200 that is not JSON becomes litellm.aimage_edit's own openai error, and its raw body is the message
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "code"), "500");
    assert_eq!(error_field(&answered, "message"), "not json");
    assert!(served.is_some());
}

async fn rejection(
    fixture: &Fixture,
    listener: &TcpListener,
    parts: &[(&str, Option<&str>, &str)],
    detail: &str,
) {
    let request = edit_request("/v1/images/edits", parts);
    let (served, response) = tokio::join!(
        provider(listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 422, "{detail}");
    let body = answered.body.as_ref().expect("a JSON body");
    assert_eq!(body["detail"], detail);
    assert!(body.get("error").is_none());
    assert!(served.is_none());
}

#[tokio::test]
async fn edit_upload_rejections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    rejection(
        &fixture,
        &listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'mask' and 'mask[]'",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[("model", None, "gpt-image-1"), ("image", None, "abc")],
        "'image' must be provided as a multipart file upload, not a string.",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[("model", None, "gpt-image-1"), ("mask", None, "abc")],
        "'mask' must be provided as a multipart file upload, not a string.",
    )
    .await;
}
