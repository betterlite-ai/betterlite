use std::fs;
use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use super::{Failure, Memory, app, failure, setup};
use crate::onboarding_routes::input::decode_claim;

#[rstest]
fn replays_the_onboarding_claim_corpus(#[files("fuzz/corpus/onboarding_claim/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let result = decode_claim(None, &bytes);
    match path.file_name().unwrap().to_str().unwrap() {
        "valid" => {
            let claim = result.unwrap();
            assert_eq!(claim.invitation_link, "invite");
            assert_eq!(claim.user_id, "alice");
            assert_eq!(claim.password.expose_secret(), "example");
        }
        "escaped" => {
            let claim = result.unwrap();
            assert!(claim.invitation_link.is_empty());
            assert_eq!(claim.user_id, "\u{03b1}");
            assert_eq!(claim.password.expose_secret(), "p\0\n\"");
        }
        "sequence" | "duplicate" | "trailing" | "non-utf8" | "deep" | "missing" | "wrong-types"
        | "truncated" => {
            result.unwrap_err();
        }
        _ => {}
    }
}

#[rstest]
#[case::vendor(
    Some("Application/Vnd.Test+JSON; charset=utf-8"),
    StatusCode::UNAUTHORIZED
)]
#[case::text(Some("text/json"), StatusCode::UNPROCESSABLE_ENTITY)]
#[case::form(
    Some("application/x-www-form-urlencoded"),
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::absent(None, StatusCode::UNAUTHORIZED)]
#[case::empty(Some(""), StatusCode::UNAUTHORIZED)]
#[case::malformed(Some("json"), StatusCode::UNPROCESSABLE_ENTITY)]
#[case::non_ascii(
    Some("application/json; charset=\u{e9}"),
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[tokio::test]
async fn claim_content_type(#[case] media: Option<&str>, #[case] status: StatusCode) {
    let bytes = include_bytes!("../../../fuzz/corpus/onboarding_claim/valid");
    let mut builder = Request::post("/onboarding/claim_token");
    if let Some(value) = media {
        builder = builder.header(header::CONTENT_TYPE, value);
    }
    let request = builder.body(Body::from(bytes.as_slice())).unwrap();
    let router = app(setup(Memory::new(Failure::None)).0);
    let response = router.oneshot(request).await.unwrap();
    if status == StatusCode::UNAUTHORIZED {
        failure(
            response,
            status,
            "Missing onboarding session for invitation link.",
        )
        .await;
    } else {
        assert_eq!(response.status(), status);
    }
}
