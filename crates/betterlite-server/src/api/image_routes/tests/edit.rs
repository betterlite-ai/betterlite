use super::*;

#[tokio::test]
async fn image_edit_form() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    array_upload_form(&fixture, &listener).await;
    single_upload_form(&fixture, &listener).await;
    plain_mask_form(&fixture, &listener).await;
    missing_image_form(&fixture, &listener).await;
}

async fn array_upload_form(fixture: &Fixture, listener: &TcpListener) {
    let parts = [
        ("image[]", Some("a.png"), "abc"),
        ("image[]", Some("b.png"), "def"),
        ("mask[]", Some("m.png"), "ghi"),
        ("mask[]", Some("n.png"), "jkl"),
        ("model", None, "gpt-image-1"),
        ("n", None, "2"),
    ];
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", &parts),
        (200, ANSWER),
    )
    .await;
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
    assert_eq!(uploads_of(&form), array_uploads());
}

fn array_uploads() -> Vec<(String, String, Vec<u8>)> {
    vec![
        (
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec(),
        ),
        (
            String::from("image[]"),
            String::from("image.png"),
            b"def".to_vec(),
        ),
        (
            String::from("mask"),
            String::from("mask.png"),
            b"ghi".to_vec(),
        ),
    ]
}

async fn single_upload_form(fixture: &Fixture, listener: &TcpListener) {
    let parts = [
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
    ];
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", &parts),
        (200, ANSWER),
    )
    .await;
    assert_eq!(answered.status, 200);
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(field_text(&form, "prompt").as_deref(), Some("paint"));
    assert_eq!(uploads_of(&form), single_image_upload());
}

fn single_image_upload() -> Vec<(String, String, Vec<u8>)> {
    vec![(
        String::from("image[]"),
        String::from("image.png"),
        b"abc".to_vec(),
    )]
}

async fn plain_mask_form(fixture: &Fixture, listener: &TcpListener) {
    // a plain mask upload without the array spelling is one mask, not a conflict
    let parts = [
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
        ("mask", Some("m.png"), "ghi"),
    ];
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", &parts),
        (200, ANSWER),
    )
    .await;
    assert_eq!(answered.status, 200);
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(
        uploads_of(&form),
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
}

async fn missing_image_form(fixture: &Fixture, listener: &TcpListener) {
    // no route-level 422 for a missing image: litellm.aimage_edit requires one, so its own validation fails with the internal error envelope and no provider call
    let before = fixture.edit.records().len();
    let parts = [("model", None, "gpt-image-1"), ("prompt", None, "paint")];
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", &parts),
        (200, ANSWER),
    )
    .await;
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "500");
    assert_eq!(
        error_field(&answered, "message"),
        "aimage_edit() missing 1 required positional argument: 'image'"
    );
    assert!(served.is_none());
    assert_eq!(fixture.edit.records().len(), before.saturating_add(1));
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

    duplicate_spelling_rejections(&fixture, &listener).await;
    string_upload_rejections(&fixture, &listener).await;
}

async fn duplicate_spelling_rejections(fixture: &Fixture, listener: &TcpListener) {
    rejection(
        fixture,
        listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
    rejection(
        fixture,
        listener,
        &[
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'mask' and 'mask[]'",
    )
    .await;
    rejection(
        fixture,
        listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
}

async fn string_upload_rejections(fixture: &Fixture, listener: &TcpListener) {
    rejection(
        fixture,
        listener,
        &[("model", None, "gpt-image-1"), ("image", None, "abc")],
        "'image' must be provided as a multipart file upload, not a string.",
    )
    .await;
    rejection(
        fixture,
        listener,
        &[("model", None, "gpt-image-1"), ("mask", None, "abc")],
        "'mask' must be provided as a multipart file upload, not a string.",
    )
    .await;
}
