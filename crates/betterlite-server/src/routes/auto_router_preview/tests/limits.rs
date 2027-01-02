#![cfg(test)]

use super::super::{Error, MAX_BYTES, PreviewError, failure, route_probe, to_bytes};
use axum::http::StatusCode;

fn tier_errors(entries: usize, padding: usize) -> Error {
    let request = r#"{"prompt":"hi","complexity_router_config":{"tier_model_configs":{"p@pad":[{}],"z@tier":[@entries]}}}"#
        .replace("@tier", &r"\n".repeat(8100))
        .replace("@entries", &vec!["{}"; entries].join(","))
        .replace("@pad", &"x".repeat(padding));
    assert!(request.len() < MAX_BYTES);
    route_probe(request.as_bytes()).unwrap_err()
}

#[tokio::test]
async fn auto_router_preview_boundaries() {
    let initial = failure(tier_errors(64, 0));
    let bytes = to_bytes(initial.into_body(), MAX_BYTES).await.unwrap();
    let remaining = MAX_BYTES.checked_sub(bytes.len()).unwrap();
    let exact = tier_errors(64, remaining);
    assert!(
        matches!(&exact, Error::Fields(issues) | Error::Sections { issues, .. } if issues.len() == 65)
    );
    let response_at_limit = failure(exact);
    assert_eq!(response_at_limit.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response_at_limit.into_body();
    assert_eq!(to_bytes(body, MAX_BYTES).await.unwrap().len(), MAX_BYTES);
    let over = tier_errors(64, remaining.saturating_add(1));
    assert!(matches!(over, Error::Invalid(PreviewError::TooLarge)));
    let response = failure(over);
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail = to_bytes(response.into_body(), MAX_BYTES).await.unwrap();
    assert_eq!(detail.as_ref(), br#"{"detail":"request exceeds 1 MiB"}"#);
    assert!(matches!(
        tier_errors(256, 0),
        Error::Invalid(PreviewError::TooLarge)
    ));
}
