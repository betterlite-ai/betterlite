use std::fs;
use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use super::{Failure, Memory, app, setup};
use crate::onboarding_routes::input::decode_claim;

#[rstest]
fn replays_the_onboarding_claim_corpus(#[files("fuzz/corpus/onboarding_claim/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let result = decode_claim(&bytes);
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
#[case::vendor("application/vnd.test+json; charset=utf-8", StatusCode::UNAUTHORIZED)]
#[case::text("text/json", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::form("application/x-www-form-urlencoded", StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn claim_content_type(#[case] media: &str, #[case] status: StatusCode) {
    let bytes = include_bytes!("../../../fuzz/corpus/onboarding_claim/valid");
    let request = Request::post("/onboarding/claim_token")
        .header(header::CONTENT_TYPE, media)
        .body(Body::from(bytes.as_slice()))
        .unwrap();
    let router = app(setup(Memory::new(Failure::None)).0);
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
}
