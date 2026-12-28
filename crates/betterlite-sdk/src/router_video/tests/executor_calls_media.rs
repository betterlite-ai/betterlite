#![cfg(test)]

use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{
    CHARACTER, JsonValue, OBJECT, class_message, file, plain_args, provider_client,
    provider_request, text,
};

#[rstest]
#[case::edit("avideo_edit", OBJECT, &[("video_id", text("v1")), ("prompt", text("snow"))])]
#[case::character("avideo_create_character", CHARACTER, &[("name", text("hero"))])]
#[tokio::test]
async fn executor_calls_infer_webm(
    #[case] name: &str,
    #[case] reply: &str,
    #[case] args: &[(&str, Json)],
) {
    let mut fields = args.to_vec();
    fields.push(("video", file("clip.webm", None, "YWJj")));
    let received = provider_request(name, reply, &fields).await;
    assert!(received.body.contains("clip.webm"));
    assert!(received.body.contains("video/webm"));
    assert!(received.body.contains("abc"));
}

#[rstest]
#[case::string(Some(text("clip")), true)]
#[case::null(Some(Json::Null), false)]
#[case::absent(None, false)]
#[tokio::test]
async fn executor_calls_edit_media_or_id(#[case] video: Option<Json>, #[case] multipart: bool) {
    let mut fields = vec![("video_id", text("v1")), ("prompt", text("snow"))];
    if let Some(media) = video {
        fields.push(("video", media));
    }
    let received = provider_request("avideo_edit", OBJECT, &fields).await;
    assert_eq!(received.head.contains("multipart/form-data"), multipart);
    assert!(received.body.contains("snow"));
    if multipart {
        assert!(received.body.contains("clip"));
        assert!(!received.body.contains("v1"));
    } else {
        let body: Json = serde_json::from_str(&received.body).unwrap();
        assert_eq!(
            body,
            serde_json::from_str::<Json>(r#"{"video":{"id":"v1"},"prompt":"snow"}"#).unwrap()
        );
    }
}

#[tokio::test]
async fn executor_calls_preserve_explicit_video_type() {
    let video = file("clip.webm", Some("video/quicktime"), "YWJj");
    let received = provider_request(
        "avideo_edit",
        OBJECT,
        &[
            ("video_id", text("v1")),
            ("prompt", text("snow")),
            ("video", video),
        ],
    )
    .await;
    assert!(received.body.contains("clip.webm"));
    assert!(received.body.contains("video/quicktime"));
    assert!(!received.body.contains("video/webm"));
}

#[rstest]
#[case::invalid_video("video", JsonValue::Bool(false))]
#[case::invalid_extra_body("extra_body", JsonValue::String("broken".to_owned()))]
#[case::invalid_tls("ssl_verify", JsonValue::String("no".to_owned()))]
#[tokio::test]
async fn executor_calls_reject_invalid_edit_args(#[case] field: &str, #[case] value: JsonValue) {
    let mut args = plain_args(&[
        ("video_id", "v1"),
        ("prompt", "snow"),
        ("custom_llm_provider", "openai"),
        ("api_base", "http://127.0.0.1:1"),
    ]);
    args.fields.insert(field.to_owned(), value);
    let error = provider_client()
        .entries()
        .edit
        .call(args)
        .await
        .unwrap_err();
    assert_eq!(error.metadata().status_code, 400);
    assert!(class_message(&error).contains(field));
}
